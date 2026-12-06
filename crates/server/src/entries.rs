//! Storing entries and reading them back (design.md, Entry status; Agent interface).

use analyzer::{
    Analysis, Author, CardContext, Choice, Claim, INDEX_VERSION, Kind, Outcome, Reference, Results,
    Role, Stage, Vocabulary, analyze, render_card,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlx::SqlitePool;

use crate::db;
use crate::link_checks::{self, LinkFlags};
use crate::provenance::Provenance;
use crate::screening::Verdict;
use crate::series::Cited;
use crate::{allowance, ids, time::now};

/// A public entry with its author, as reads need it.
pub struct PublicEntry {
    pub seq: i64,
    pub id: String,
    pub source: String,
    pub account_id: String,
    /// `None` once the account is deleted.
    pub display_name: Option<String>,
    /// The linked GitHub account's login, while the card shows it.
    pub github_login: Option<String>,
    pub submitted_at: String,
    pub published_at: Option<String>,
    /// The version this one replaced.
    pub previous_id: Option<String>,
    /// The public version that replaced this one.
    pub superseded_by: Option<String>,
    /// The screen's doubt that the body matches `outcome`, for the card.
    pub screening_note: Option<String>,
    /// It cites an attachment set.
    pub code_attached: bool,
    /// The link checks' flags (`link_checks::LinkFlags`).
    pub code_link_dead: bool,
    pub logs_link_dead: bool,
    /// The `link_flags` view's `pin_flag` (`link_checks::pin_flag`).
    pub pin_flag: Option<String>,
    /// The entry its author's `superseded_by` names, as [`named_successor`] found it.
    pub named_successor: Option<String>,
}

/// The card context only the server knows: the entry's ID and its author, whose
/// name is `None` once the account is deleted, with the GitHub login it linked.
pub fn card_context(
    id: &str,
    account_id: &str,
    display_name: Option<&str>,
    github_login: Option<&str>,
) -> CardContext {
    CardContext {
        id: Some(id.to_string()),
        author: Some(Author {
            display_name: display_name.map(str::to_string),
            account_id: account_id.to_string(),
            handles: github_login.into_iter().map(github_handle).collect(),
        }),
        ..CardContext::default()
    }
}

/// The card context of an entry not yet public, as its author sees it: its
/// attachment set, checked at submission, means "code attached", and the entry its
/// `superseded_by` names shows once that entry is public.
pub async fn own_card_context(
    pool: &SqlitePool,
    id: &str,
    account_id: &str,
    display_name: &str,
    analysis: &Analysis,
) -> Result<CardContext, sqlx::Error> {
    let github_login = sqlx::query_scalar!(
        "SELECT login FROM github_handles WHERE account_id = ?",
        account_id
    )
    .fetch_optional(pool)
    .await?;
    Ok(CardContext {
        code_attached: analysis.fields.attachments.is_some(),
        superseded_by: named_successor(pool, account_id, id, analysis).await?,
        ..card_context(id, account_id, Some(display_name), github_login.as_deref())
    })
}

/// A linked GitHub login as the card and the `author:` line show it.
pub fn github_handle(login: &str) -> String {
    format!("github:{login}")
}

impl PublicEntry {
    /// The card, rendered from the stored text by the current analyzer.
    pub fn card(&self) -> String {
        self.card_from(&analyze(&self.source))
    }

    /// The card and the outcome its stamp shows, from one reading of the entry.
    pub fn card_and_outcome(&self) -> (String, Choice<Outcome>) {
        let analysis = analyze(&self.source);
        let card = self.card_from(&analysis);
        (card, analysis.fields.outcome)
    }

    /// The card from `analysis`, this entry's. It is superseded by its newer public
    /// version, if any, or else by the entry its author named, as the server found it.
    pub fn card_from(&self, analysis: &Analysis) -> String {
        let flags = LinkFlags {
            code_link_dead: self.code_link_dead,
            logs_link_dead: self.logs_link_dead,
            pin: link_checks::pin_flag(self.pin_flag.as_deref()),
        };
        let context = flags.on(CardContext {
            superseded_by: self
                .superseded_by
                .clone()
                .or_else(|| self.named_successor.clone()),
            screening_note: self.screening_note.clone(),
            code_attached: self.code_attached,
            ..card_context(
                &self.id,
                &self.account_id,
                self.display_name.as_deref(),
                self.github_login.as_deref(),
            )
        });
        render_card(analysis, &context)
    }
}

/// The columns search filters on, as an analysis gives them.
struct Columns {
    outcome: Option<&'static str>,
    kind: Option<&'static str>,
    stage: Option<&'static str>,
    version: i64,
}

fn columns(analysis: &Analysis) -> Columns {
    let fields = &analysis.fields;
    Columns {
        outcome: fields.outcome.known().map(|outcome| outcome.name()),
        kind: match &fields.kind {
            Choice::Absent => Some("experiment"),
            kind => kind.known().map(|kind| kind.name()),
        },
        stage: fields.stage.known().map(|stage| stage.name()),
        version: i64::from(analyzer::ANALYZER_VERSION),
    }
}

/// The entry a new version replaces: its row, and the first submission date of its
/// chain, which the version keeps (design.md, Entry lifecycle).
pub struct Previous<'a> {
    pub seq: i64,
    pub first_submitted_at: &'a str,
}

/// An accepted submission, as `insert_on` stores it.
pub struct NewEntry<'a> {
    pub account_id: &'a str,
    /// The token that submitted it, the only one that may delete it while pending.
    pub token_id: &'a str,
    pub source: &'a str,
    pub analysis: &'a Analysis,
    /// When its hold ends.
    pub hold_until: &'a str,
    /// The entry it is a new version of.
    pub previous: Option<Previous<'a>>,
    /// The batch it came in.
    pub batch_seq: Option<i64>,
    /// Whether its `slug` is new for the account: a first submission's, or one a new
    /// version gives a chain that had none. Checked as free beforehand.
    pub register_slug: bool,
    /// The series version it cites, checked beforehand.
    pub series: Option<&'a Cited>,
    /// The attachment set it cites, checked beforehand to be its account's.
    pub attachments: Option<i64>,
    /// The skill and User-Agent of the request that sent it.
    pub provenance: &'a Provenance,
}

/// Stores an accepted submission as `pending` until its hold ends, with the columns
/// search filters on, in the caller's transaction, and returns its row number and ID.
/// A batch stores all its members in one. A first version with a `slug` registers it
/// for the account, and the entry's `uses_runs` are recorded; both were checked
/// beforehand.
pub async fn insert_on(
    transaction: &mut sqlx::SqliteConnection,
    entry: &NewEntry<'_>,
) -> Result<(i64, String), sqlx::Error> {
    let NewEntry {
        account_id,
        token_id,
        source,
        analysis,
        hold_until,
        ref previous,
        batch_seq,
        register_slug,
        series,
        attachments,
        provenance,
    } = *entry;
    let id = ids::new_id();
    let submitted_at = now();
    let first_submitted_at = previous
        .as_ref()
        .map_or(submitted_at.as_str(), |p| p.first_submitted_at);
    let previous_seq = previous.as_ref().map(|p| p.seq);
    let columns = columns(analysis);
    let (series_seq, series_version, series_section) = series_columns(series);
    let seq = sqlx::query_scalar!(
        r#"INSERT INTO entries (id, account_id, status, source, submitted_at, first_submitted_at,
               analyzer_version, outcome, kind, stage, hold_until, previous_seq,
               batch_seq, series_seq, series_version, series_section, attachment_set_seq,
               token_id, skill, user_agent)
           VALUES (?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
           RETURNING seq AS "seq!: i64""#,
        id,
        account_id,
        source,
        submitted_at,
        first_submitted_at,
        columns.version,
        columns.outcome,
        columns.kind,
        columns.stage,
        hold_until,
        previous_seq,
        batch_seq,
        series_seq,
        series_version,
        series_section,
        attachments,
        token_id,
        provenance.skill,
        provenance.user_agent
    )
    .fetch_one(&mut *transaction)
    .await?;
    write_derived(&mut *transaction, seq, analysis, previous_seq).await?;
    if let (Some(slug), true) = (&analysis.fields.slug, register_slug) {
        sqlx::query!(
            "INSERT INTO slugs (account_id, slug, entry_seq) VALUES (?, ?, ?)",
            account_id,
            slug,
            seq
        )
        .execute(&mut *transaction)
        .await?;
    }
    write_runs(&mut *transaction, seq, account_id, analysis).await?;
    Ok((seq, id))
}

/// The entry columns that record a cited series version.
fn series_columns(series: Option<&Cited>) -> (Option<i64>, Option<i64>, Option<&str>) {
    match series {
        Some(cited) => (
            Some(cited.series_seq),
            Some(cited.version),
            cited.section.as_deref(),
        ),
        None => (None, None, None),
    }
}

/// Records which declared runs an entry uses.
async fn write_runs(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
    account_id: &str,
    analysis: &Analysis,
) -> Result<(), sqlx::Error> {
    for run in &analysis.fields.uses_runs {
        sqlx::query!(
            "INSERT INTO entry_runs (entry_seq, account_id, run_id) VALUES (?, ?, ?)",
            seq,
            account_id,
            run
        )
        .execute(&mut *transaction)
        .await?;
    }
    Ok(())
}

/// What a PUT sends in place of a pending entry: the accepted text and what was read
/// from it, the end of its new hold, and the token that sent it.
pub struct Replacement<'a> {
    /// The token that sent it, which becomes the one that may delete the entry.
    pub token_id: &'a str,
    pub source: &'a str,
    pub analysis: &'a Analysis,
    pub hold_until: &'a str,
    /// The series version it cites, checked beforehand.
    pub series: Option<&'a Cited>,
    /// The attachment set it cites, checked beforehand to be its account's.
    pub attachments: Option<i64>,
    /// The skill and User-Agent of the request that sent the new text.
    pub provenance: &'a Provenance,
}

/// Replaces pending entry `seq`'s text and everything read from it with
/// `replacement`, and restarts its hold, in the caller's transaction. Its ID and
/// first submission date stay. Returns false if it is no longer pending.
pub async fn replace_on(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
    replacement: &Replacement<'_>,
) -> Result<bool, sqlx::Error> {
    let Replacement {
        token_id,
        source,
        analysis,
        hold_until,
        series,
        attachments,
        provenance,
    } = *replacement;
    let submitted_at = now();
    let columns = columns(analysis);
    let (series_seq, series_version, series_section) = series_columns(series);
    let done = sqlx::query!(
        "UPDATE entries SET source = ?, submitted_at = ?,
             analyzer_version = ?, outcome = ?, kind = ?, stage = ?, hold_until = ?,
             series_seq = ?, series_version = ?, series_section = ?, series_removed_at = NULL,
             attachment_set_seq = ?, token_id = ?, skill = ?, user_agent = ?
         WHERE seq = ? AND status = 'pending'",
        source,
        submitted_at,
        columns.version,
        columns.outcome,
        columns.kind,
        columns.stage,
        hold_until,
        series_seq,
        series_version,
        series_section,
        attachments,
        token_id,
        provenance.skill,
        provenance.user_agent,
        seq
    )
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    sqlx::query!("DELETE FROM entry_models WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_tags WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_rows WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_unknown_fields WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_runs WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_references WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    let kept = sqlx::query!(
        "SELECT previous_seq, batch_seq, account_id FROM entries WHERE seq = ?",
        seq
    )
    .fetch_one(&mut *transaction)
    .await?;
    write_derived(&mut *transaction, seq, analysis, kept.previous_seq).await?;
    write_runs(&mut *transaction, seq, &kept.account_id, analysis).await?;
    // A batch is held as one: a PUT on any member restarts every member's hold.
    if let Some(batch_seq) = kept.batch_seq {
        sqlx::query!(
            "UPDATE entries SET hold_until = ? WHERE batch_seq = ? AND status = 'pending'",
            hold_until,
            batch_seq
        )
        .execute(&mut *transaction)
        .await?;
    }
    Ok(true)
}

/// The most unknown field names stored for one entry: they feed the owner's report,
/// which one account could otherwise fill with thousands of rows an entry (#80).
/// The entry's text keeps every field.
const MAX_UNKNOWN_FIELDS: usize = 50;
/// The most characters of an unknown field's name that are stored.
const MAX_UNKNOWN_FIELD_CHARS: usize = 100;

/// Stores the models, tags, rows and unknown field names read from an entry: of
/// the names, the first [`MAX_UNKNOWN_FIELDS`], each cut to
/// [`MAX_UNKNOWN_FIELD_CHARS`] characters.
/// A version that points to a paper and has no Results table of its own carries the
/// rows of the version before it, which carried its own predecessor's, so search
/// still finds the chain's newest numbers (design.md, Entry lifecycle).
async fn write_derived(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
    analysis: &Analysis,
    previous_seq: Option<i64>,
) -> Result<(), sqlx::Error> {
    let fields = &analysis.fields;
    for model in &fields.models {
        let Some(name) = &model.name else { continue };
        let role = match &model.role {
            Choice::Absent => None,
            role => Some(role.known().map_or("unrecognized", Role::name)),
        };
        sqlx::query!(
            "INSERT INTO entry_models (entry_seq, name, role) VALUES (?, ?, ?)",
            seq,
            name,
            role
        )
        .execute(&mut *transaction)
        .await?;
    }
    write_tags(&mut *transaction, seq, analysis).await?;
    if let Results::Read(table) = &analysis.results {
        for (position, row) in (1_i64..).zip(&table.rows) {
            let model = row.cell("model");
            let claim = row.claim.map(|claim| claim.name());
            sqlx::query!(
                "INSERT INTO entry_rows (entry_seq, position, model, claim) VALUES (?, ?, ?, ?)",
                seq,
                position,
                model,
                claim
            )
            .execute(&mut *transaction)
            .await?;
        }
    } else if let (Some(previous), Some(_), None) = (
        previous_seq,
        &analysis.fields.published_in,
        &analysis.sections.results,
    ) {
        // Only with no `## Results` section at all: one the analyzer can't read is
        // still the version's own, and may retract the numbers.
        sqlx::query!(
            "INSERT INTO entry_rows (entry_seq, position, model, claim)
             SELECT ?, position, model, claim FROM entry_rows WHERE entry_seq = ?",
            seq,
            previous
        )
        .execute(&mut *transaction)
        .await?;
    }
    for name in analysis.unrecognized_fields.iter().take(MAX_UNKNOWN_FIELDS) {
        let name: String = name.chars().take(MAX_UNKNOWN_FIELD_CHARS).collect();
        sqlx::query!(
            "INSERT INTO entry_unknown_fields (entry_seq, name) VALUES (?, ?)",
            seq,
            name
        )
        .execute(&mut *transaction)
        .await?;
    }
    write_references(&mut *transaction, seq, analysis, previous_seq).await
}

/// Stores an entry's tags as the analyzer reads them, the ones its card shows, for
/// `/tags` and search's `tag` filter.
async fn write_tags(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
    analysis: &Analysis,
) -> Result<(), sqlx::Error> {
    for tag in &analysis.fields.tags {
        sqlx::query!(
            "INSERT INTO entry_tags (entry_seq, tag) VALUES (?, ?)",
            seq,
            tag
        )
        .execute(&mut *transaction)
        .await?;
    }
    Ok(())
}

/// Stores the keys of what an entry's `replicates` and `reanalyzes` name, for search's
/// `cites` filter. A version that points to a paper and names nothing itself carries
/// the version before it's, as its rows are carried (see `write_derived`).
async fn write_references(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
    analysis: &Analysis,
    previous_seq: Option<i64>,
) -> Result<(), sqlx::Error> {
    let fields = &analysis.fields;
    let relations = fields.follow_ups();
    let names_nothing = relations.iter().all(|(_, items)| items.is_empty());
    if let (true, Some(previous), Some(_)) = (names_nothing, previous_seq, &fields.published_in) {
        sqlx::query!(
            "INSERT INTO entry_references (entry_seq, relation, position, key)
             SELECT ?, relation, position, key FROM entry_references WHERE entry_seq = ?",
            seq,
            previous
        )
        .execute(&mut *transaction)
        .await?;
        return Ok(());
    }
    for (relation, items) in relations {
        for (position, item) in (1_i64..).zip(items) {
            let Some(key) = Reference::parse(item).map(|reference| reference.key()) else {
                continue;
            };
            sqlx::query!(
                "INSERT INTO entry_references (entry_seq, relation, position, key)
                 VALUES (?, ?, ?, ?)",
                seq,
                relation,
                position,
                key
            )
            .execute(&mut *transaction)
            .await?;
        }
    }
    Ok(())
}

/// Rebuilds `entry_references` and `entry_tags` from every entry's text when what
/// they hold is of an older [`INDEX_VERSION`] than the analyzer's, or was never
/// filled: entries stored before then get theirs. In seq order, so a version that
/// carries its predecessor's keys finds them. Rows of a newer version, after a
/// rollback, stay. The version is kept in the row `entry_references`, which every
/// binary since that table lowers to its own after a rollback, so the next newer one
/// rebuilds both tables, the tags an older binary stored included.
pub async fn rebuild_stale_index(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let current = i64::from(INDEX_VERSION);
    let mut transaction = crate::db::write_tx(pool).await?;
    let stored =
        sqlx::query_scalar!("SELECT version FROM derived_versions WHERE name = 'entry_references'")
            .fetch_optional(&mut *transaction)
            .await?;
    if stored == Some(current) {
        return Ok(());
    }
    if stored.is_some_and(|stored| stored > current) {
        // A newer binary built these, and this one runs after a rollback: rebuilding
        // every entry at startup could outlast the install's health check. It keeps
        // the rows and records its own format, the one it writes from now on, so the
        // next newer binary rebuilds them all.
        sqlx::query!(
            "UPDATE derived_versions SET version = ? WHERE name = 'entry_references'",
            current
        )
        .execute(&mut *transaction)
        .await?;
        return transaction.commit().await;
    }
    sqlx::query!("DELETE FROM entry_references")
        .execute(&mut *transaction)
        .await?;
    sqlx::query!("DELETE FROM entry_tags")
        .execute(&mut *transaction)
        .await?;
    let entries = sqlx::query!(
        r#"SELECT seq AS "seq!: i64", source, previous_seq FROM entries ORDER BY seq"#
    )
    .fetch_all(&mut *transaction)
    .await?;
    for entry in entries {
        let analysis = analyze(&entry.source);
        write_references(&mut transaction, entry.seq, &analysis, entry.previous_seq).await?;
        write_tags(&mut transaction, entry.seq, &analysis).await?;
    }
    sqlx::query!(
        "INSERT INTO derived_versions (name, version) VALUES ('entry_references', ?)
         ON CONFLICT (name) DO UPDATE SET version = excluded.version",
        current
    )
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await
}

/// An entry that isn't public, as its author's token sees it.
pub struct OwnEntry {
    pub seq: i64,
    pub id: String,
    pub status: String,
    pub source: String,
    pub hold_until: Option<String>,
    /// When its chain's first version came in.
    pub first_submitted_at: String,
    /// The version this one replaced.
    pub previous_id: Option<String>,
    /// The batch it came in, which publishes as one.
    pub batch_seq: Option<i64>,
    /// Why screening rejected it, a JSON array of strings.
    pub rejection_reasons: Option<String>,
}

/// The entry `id` if `account_id` wrote it.
pub async fn own_entry(
    pool: &SqlitePool,
    id: &str,
    account_id: &str,
) -> Result<Option<OwnEntry>, sqlx::Error> {
    sqlx::query_as!(
        OwnEntry,
        r#"SELECT seq AS "seq!: i64", id, status, source, hold_until,
                  first_submitted_at,
                  (SELECT p.id FROM entries p WHERE p.seq = entries.previous_seq) AS "previous_id?",
                  batch_seq, rejection_reasons
           FROM entries WHERE id = ? AND account_id = ?"#,
        id,
        account_id
    )
    .fetch_optional(pool)
    .await
}

/// Ends a pending entry's hold: moves it to `screening` and returns its text, or
/// `None` if something else ended the hold first. With `due_by`, only if the hold
/// ends by then, so a PUT that restarted it since the entry was listed as due wins.
pub async fn start_screening(
    pool: &SqlitePool,
    seq: i64,
    due_by: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    to_screening(pool, seq, "pending", due_by).await
}

/// Moves entry `seq` from `from` to `screening`, as a hold's end does: it joins the
/// screening queue one place behind its account's last waiting entry (design.md: the
/// fair queue; `to_review` places it in the review queue alike), and its hold is
/// over. With `due_by`, only if its hold ends by then.
async fn to_screening(
    pool: &SqlitePool,
    seq: i64,
    from: &str,
    due_by: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "UPDATE entries SET status = 'screening', hold_until = NULL, screen_verdict = NULL,
             queue_position = 1 + COALESCE((
                 SELECT MAX(w.queue_position) FROM entries w
                 WHERE w.account_id = entries.account_id AND w.status = 'screening'
                   AND w.screen_verdict IS NULL), 0)
         WHERE seq = ?1 AND status = ?3 AND (?2 IS NULL OR hold_until <= ?2)
         RETURNING source",
        seq,
        due_by,
        from
    )
    .fetch_optional(pool)
    .await
}

/// The pending entries whose hold ends at or before `now`.
pub async fn due(pool: &SqlitePool, now: &str) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT seq AS "seq!: i64" FROM entries WHERE status = 'pending' AND hold_until <= ?
           ORDER BY hold_until, seq"#,
        now
    )
    .fetch_all(pool)
    .await
}

/// Makes a screened entry public and adds it to the search index. False if it was no
/// longer in `screening`: something else placed it.
pub async fn publish(
    pool: &SqlitePool,
    seq: i64,
    analysis: &Analysis,
) -> Result<bool, sqlx::Error> {
    let published_at = now();
    let fields = &analysis.fields;
    let mut transaction = crate::db::write_tx(pool).await?;
    // Only from `screening`, so an entry placed twice is indexed once.
    let Some(source) = sqlx::query_scalar!(
        "UPDATE entries SET status = 'public', published_at = ?
         WHERE seq = ? AND screen_verdict = 'pass' AND status = 'screening'
         RETURNING source",
        published_at,
        seq
    )
    .fetch_optional(&mut *transaction)
    .await?
    else {
        return Ok(false);
    };
    index(&mut transaction, seq, fields, &source).await?;
    crate::series::mark_readable(&mut transaction).await?;
    transaction.commit().await?;
    Ok(true)
}

/// Adds public entry `seq` to the search index.
async fn index(
    connection: &mut sqlx::SqliteConnection,
    seq: i64,
    fields: &analyzer::Fields,
    source: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO entries_fts (rowid, title, hypothesis, safety_motivation, body)
         VALUES (?, ?, ?, ?, ?)",
        seq,
        fields.title,
        fields.hypothesis,
        fields.safety_motivation,
        source
    )
    .execute(&mut *connection)
    .await?;
    Ok(())
}

/// The latest public version of the chain public entry `seq` is in: a version comes
/// after the one it replaced, so it has the higher seq.
pub async fn latest_public_seq(pool: &SqlitePool, seq: i64) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar!(
        r#"WITH RECURSIVE later(seq) AS (
             SELECT ?1
             UNION
             SELECT n.seq FROM later l JOIN entries n ON n.previous_seq = l.seq
             WHERE n.status = 'public')
           SELECT MAX(seq) AS "seq!: i64" FROM later"#,
        seq
    )
    .fetch_one(pool)
    .await
}

/// The entry that `account_id`'s entry `own_id`, read as `analysis`, names in its
/// `superseded_by`, as the card may show it (the owner's decision, 2026-11-21): the
/// latest public version of the chain of the account's entry with that ID, or of the
/// chain the account gave that slug, unless that is a version of `own_id`'s own
/// chain. `None` when there is no such entry, or no value in a form the server reads.
pub async fn named_successor(
    pool: &SqlitePool,
    account_id: &str,
    own_id: &str,
    analysis: &Analysis,
) -> Result<Option<String>, sqlx::Error> {
    let Some(value) = analysis.fields.superseded_by.as_deref() else {
        return Ok(None);
    };
    let found = match Reference::parse(value) {
        Some(Reference::Entry(id)) => latest_public_version(pool, account_id, &id).await?,
        Some(Reference::Slug(slug)) => {
            public_by_slugs(pool, account_id, &BTreeSet::from([slug.clone()]))
                .await?
                .remove(&slug)
        }
        _ => None,
    };
    match found {
        Some(found) if !same_chain(pool, own_id, &found).await? => Ok(Some(found)),
        _ => Ok(None),
    }
}

/// Whether entries `a` and `b` are versions of one chain, or the same entry.
async fn same_chain(pool: &SqlitePool, a: &str, b: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"WITH RECURSIVE
             earlier(seq, previous_seq) AS (
               SELECT seq, previous_seq FROM entries WHERE id = ?1
               UNION ALL
               SELECT e.seq, e.previous_seq FROM entries e JOIN earlier p ON e.seq = p.previous_seq
             ),
             later(seq) AS (
               SELECT seq FROM entries WHERE id = ?1
               UNION ALL
               SELECT e.seq FROM entries e JOIN later l ON e.previous_seq = l.seq
             )
           SELECT EXISTS (SELECT 1 FROM entries
               WHERE id = ?2 AND (seq IN (SELECT seq FROM earlier) OR seq IN (SELECT seq FROM later)))
             AS "same!: bool""#,
        a,
        b
    )
    .fetch_one(pool)
    .await
}

/// The latest public version of the chain that `account_id`'s entry `id` starts.
async fn latest_public_version(
    pool: &SqlitePool,
    account_id: &str,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"WITH RECURSIVE chain(seq) AS (
               SELECT seq FROM entries WHERE id = ?1 AND account_id = ?2
               UNION ALL
               SELECT e.seq FROM entries e JOIN chain c ON e.previous_seq = c.seq
           )
           SELECT e.id AS "id!" FROM entries e JOIN chain c ON c.seq = e.seq
           WHERE e.status = 'public' ORDER BY e.seq DESC LIMIT 1"#,
        id,
        account_id
    )
    .fetch_optional(pool)
    .await
}

/// `entries` with each one's [`named_successor`] filled in. Only an entry whose text
/// names the field is read again.
async fn with_named_successors(
    pool: &SqlitePool,
    mut entries: Vec<PublicEntry>,
) -> Result<Vec<PublicEntry>, sqlx::Error> {
    for entry in &mut entries {
        if entry.source.contains("superseded_by") {
            let analysis = analyze(&entry.source);
            entry.named_successor =
                named_successor(pool, &entry.account_id, &entry.id, &analysis).await?;
        }
    }
    Ok(entries)
}

/// A public entry by ID.
pub async fn public_entry(pool: &SqlitePool, id: &str) -> Result<Option<PublicEntry>, sqlx::Error> {
    let entry = sqlx::query_as!(
        PublicEntry,
        r#"SELECT e.seq AS "seq!: i64", e.id, e.source, e.account_id,
                  a.display_name AS "display_name?: String", h.login AS "github_login?: String", e.submitted_at, e.published_at,
                  (SELECT p.id FROM entries p WHERE p.seq = e.previous_seq AND p.status = 'public') AS "previous_id?",
                  (SELECT n.id FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public') AS "superseded_by?",
                  e.screening_note,
                  e.attachment_set_seq IS NOT NULL AS "code_attached!: bool",
                  IFNULL(f.code_link_dead, 0) AS "code_link_dead!: bool",
                  IFNULL(f.logs_link_dead, 0) AS "logs_link_dead!: bool",
                  f.pin_flag AS "pin_flag?: String",
                  -- Filled by `with_named_successors`, after the query.
                  NULL AS "named_successor?: String"
         FROM entries e JOIN authors a ON a.id = e.account_id
         LEFT JOIN github_handles h ON h.account_id = e.account_id
         LEFT JOIN link_flags f ON f.entry_seq = e.seq
         WHERE e.id = ? AND e.status = 'public'"#,
        id
    )
    .fetch_optional(pool)
    .await?;
    Ok(with_named_successors(pool, entry.into_iter().collect())
        .await?
        .pop())
}

/// What `/search` filters on. `None` means no filter.
#[derive(Debug, Default)]
pub struct Filters {
    /// An FTS5 query, already made safe by `fts_query`.
    pub words: Option<String>,
    pub outcome: Option<Outcome>,
    pub kind: Option<Kind>,
    pub stage: Option<Stage>,
    pub tag: Option<String>,
    /// A model that was a subject (or had no role given).
    pub model: Option<String>,
    pub row_model: Option<String>,
    pub row_claim: Option<Claim>,
    /// The key of a work entries name in `replicates` or `reanalyzes`, never a slug's.
    /// A public entry's ID stands for every public version of its chain, and for the
    /// chain's slug among its own account's entries.
    pub cites: Option<String>,
    /// Leaves out entries whose author is an admin, as the home page's Recent does
    /// (design.md, Pages for people).
    pub without_admins: bool,
}

/// The order of results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// By relevance when there are words, then the newest first.
    #[default]
    Newest,
    /// A new random order on each call, whatever the words.
    Random,
    /// Only entries read since `since` (a UTC day), the most readers first, then the
    /// newest (design.md, Agent interface: the read counter).
    MostRead { since: time::Date },
}

impl Order {
    fn name(self) -> &'static str {
        match self {
            Order::Newest => "newest",
            Order::Random => "random",
            Order::MostRead { .. } => "read",
        }
    }
}

impl Found {
    /// How many readers entry `seq` had in the window, when ranked by them.
    pub fn readers(&self, seq: i64) -> Option<i64> {
        self.readers.get(&seq).copied()
    }

    /// Cuts results fetched one past `limit` back to `limit`, and says whether more
    /// followed.
    pub fn cut_to(&mut self, limit: i64) -> bool {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = self.entries.len() > limit;
        self.entries.truncate(limit);
        more
    }
}

/// A page of search results, and how many public entries match in all.
pub struct Found {
    pub entries: Vec<PublicEntry>,
    /// Every match, across pages; 0 when the page is past the last.
    pub total: i64,
    /// Under `Order::MostRead`, each entry's readers in the window, by its seq.
    readers: HashMap<i64, i64>,
}

/// Public entries matching `filters`: best match first when there are search words
/// (bm25, with the title weighted most), otherwise newest first.
pub async fn search(
    pool: &SqlitePool,
    filters: &Filters,
    order: Order,
    limit: i64,
    offset: i64,
) -> Result<Found, sqlx::Error> {
    let order_name = order.name();
    let since = match order {
        Order::MostRead { since } => Some(since.to_string()),
        Order::Newest | Order::Random => None,
    };
    let outcome = filters.outcome.map(Outcome::name);
    let kind = filters.kind.map(Kind::name);
    let stage = filters.stage.map(Stage::name);
    let row_claim = filters.row_claim.map(Claim::name);
    let mut connection = db::with_deadline(pool, crate::search::STATEMENT_BUDGET).await?;
    let rows = sqlx::query!(
        r#"WITH RECURSIVE
             -- The entries the words match, each with its rank, from one run of the
             -- MATCH: materialized, so the join below can't run it again per entry.
             -- The first term keeps MATCH from running on NULL, which is an error.
             matched(seq, rank) AS MATERIALIZED (
               SELECT rowid, bm25(entries_fts, 10.0, 5.0, 2.0, 1.0) FROM entries_fts
               WHERE ?1 IS NOT NULL AND entries_fts MATCH ?1),
             -- `cites` names a public entry: the public versions of its chain, and
             -- its slug if a public version registered it, stand for it too. A
             -- version that isn't public never widens the match (design.md, Agent
             -- interface).
             named(seq) AS (SELECT seq FROM entries WHERE id = ?11 AND status = 'public'),
             back(seq, previous_seq) AS (
               SELECT n.seq, p.previous_seq FROM named n JOIN entries p ON p.seq = n.seq
               UNION
               SELECT p.seq, p.previous_seq FROM back b JOIN entries p ON p.seq = b.previous_seq),
             chain(seq) AS (
               SELECT seq FROM back WHERE previous_seq IS NULL
               UNION
               SELECT n.seq FROM chain c JOIN entries n ON n.previous_seq = c.seq),
             cited(key, account_id) AS (
               SELECT ?11, NULL WHERE ?11 IS NOT NULL
               UNION
               SELECT v.id, NULL FROM chain c JOIN entries v ON v.seq = c.seq
               WHERE v.status = 'public'
               UNION
               SELECT 'slug:' || s.slug, s.account_id FROM slugs s
               JOIN chain c ON c.seq = s.entry_seq
               JOIN entries r ON r.seq = s.entry_seq
               WHERE r.status = 'public'),
             -- Readers in Most read's window: the closed days' counts, and the rows
             -- of days the tidier hasn't closed yet.
             read_counts(seq, readers) AS (
               SELECT entry_seq, SUM(n) FROM (
                 SELECT entry_seq, readers AS n FROM entry_reads_daily WHERE day >= ?13
                 UNION ALL
                 SELECT entry_seq, 1 FROM entry_readers WHERE day >= ?13)
               WHERE ?13 IS NOT NULL GROUP BY entry_seq)
           SELECT e.seq AS "seq!: i64", e.id, e.source, e.account_id,
                  a.display_name AS "display_name?: String", h.login AS "github_login?: String", e.submitted_at, e.published_at,
                  (SELECT p.id FROM entries p WHERE p.seq = e.previous_seq AND p.status = 'public') AS "previous_id?",
                  (SELECT n.id FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public') AS "superseded_by?",
                  e.screening_note,
                  e.attachment_set_seq IS NOT NULL AS "code_attached!: bool",
                  IFNULL(f.code_link_dead, 0) AS "code_link_dead!: bool",
                  IFNULL(f.logs_link_dead, 0) AS "logs_link_dead!: bool",
                  f.pin_flag AS "pin_flag?: String",
                  IFNULL(rc.readers, 0) AS "readers!: i64",
                  -- Every match, before LIMIT: the sort visits them all anyway.
                  COUNT(*) OVER () AS "total!: i64"
           FROM entries e JOIN authors a ON a.id = e.account_id
         LEFT JOIN github_handles h ON h.account_id = e.account_id
           LEFT JOIN link_flags f ON f.entry_seq = e.seq
           LEFT JOIN read_counts rc ON rc.seq = e.seq
           LEFT JOIN matched m ON m.seq = e.seq
           WHERE e.status = 'public'
             AND (?12 <> 'read' OR rc.readers > 0)
             -- Only the latest version in each chain (design.md, Entry lifecycle).
             AND NOT EXISTS (SELECT 1 FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public')
             AND (?1 IS NULL OR m.seq IS NOT NULL)
             AND (?2 IS NULL OR e.outcome = ?2)
             AND (?3 IS NULL OR e.kind = ?3)
             AND (?4 IS NULL OR e.stage = ?4)
             AND (?5 IS NULL OR e.seq IN (SELECT entry_seq FROM entry_tags WHERE tag = ?5))
             AND (?6 IS NULL OR e.seq IN (SELECT entry_seq FROM entry_models
                                          WHERE name = ?6 AND (role IS NULL OR role = 'subject')))
             AND ((?7 IS NULL AND ?8 IS NULL) OR e.seq IN (
                    SELECT entry_seq FROM entry_rows
                    WHERE (?7 IS NULL OR model = ?7) AND (?8 IS NULL OR claim = ?8)))
             -- A slug names an entry only among its own account's.
             AND (?11 IS NULL OR EXISTS (
                    SELECT 1 FROM entry_references r JOIN cited k ON k.key = r.key
                    WHERE r.entry_seq = e.seq
                      AND (k.account_id IS NULL OR k.account_id = e.account_id)))
             AND (?14 = 0 OR NOT EXISTS (
                    SELECT 1 FROM accounts o WHERE o.id = e.account_id AND o.is_admin = 1))
           ORDER BY
             CASE WHEN ?12 = 'random' THEN random() END,
             CASE WHEN ?12 = 'read' THEN -rc.readers END,
             m.rank,
             e.published_at DESC, e.seq DESC
           LIMIT ?9 OFFSET ?10"#,
        filters.words,
        outcome,
        kind,
        stage,
        filters.tag,
        filters.model,
        filters.row_model,
        row_claim,
        limit,
        offset,
        filters.cites,
        order_name,
        since,
        filters.without_admins
    )
    .fetch_all(&mut *connection)
    .await?;
    // The lookups below take a connection of their own, outside the search's budget.
    drop(connection);
    let total = rows.first().map_or(0, |row| row.total);
    let readers = match order {
        Order::MostRead { .. } => rows.iter().map(|row| (row.seq, row.readers)).collect(),
        Order::Newest | Order::Random => HashMap::new(),
    };
    let entries = rows
        .into_iter()
        .map(|row| PublicEntry {
            seq: row.seq,
            id: row.id,
            source: row.source,
            account_id: row.account_id,
            display_name: row.display_name,
            github_login: row.github_login,
            submitted_at: row.submitted_at,
            published_at: row.published_at,
            previous_id: row.previous_id,
            superseded_by: row.superseded_by,
            screening_note: row.screening_note,
            code_attached: row.code_attached,
            code_link_dead: row.code_link_dead,
            logs_link_dead: row.logs_link_dead,
            pin_flag: row.pin_flag,
            named_successor: None,
        })
        .collect();
    let entries = with_named_successors(pool, entries).await?;
    Ok(Found {
        entries,
        total,
        readers,
    })
}

/// Every public entry, oldest first, for `/cards.txt`.
pub async fn all_public(pool: &SqlitePool) -> Result<Vec<PublicEntry>, sqlx::Error> {
    let entries = sqlx::query_as!(
        PublicEntry,
        r#"SELECT e.seq AS "seq!: i64", e.id, e.source, e.account_id,
                  a.display_name AS "display_name?: String", h.login AS "github_login?: String", e.submitted_at, e.published_at,
                  (SELECT p.id FROM entries p WHERE p.seq = e.previous_seq AND p.status = 'public') AS "previous_id?",
                  (SELECT n.id FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public') AS "superseded_by?",
                  e.screening_note,
                  e.attachment_set_seq IS NOT NULL AS "code_attached!: bool",
                  IFNULL(f.code_link_dead, 0) AS "code_link_dead!: bool",
                  IFNULL(f.logs_link_dead, 0) AS "logs_link_dead!: bool",
                  f.pin_flag AS "pin_flag?: String",
                  -- Filled by `with_named_successors`, after the query.
                  NULL AS "named_successor?: String"
         FROM entries e JOIN authors a ON a.id = e.account_id
         LEFT JOIN github_handles h ON h.account_id = e.account_id
         LEFT JOIN link_flags f ON f.entry_seq = e.seq
         WHERE e.status = 'public'
           AND NOT EXISTS (SELECT 1 FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public')
         ORDER BY e.seq"#
    )
    .fetch_all(pool)
    .await?;
    with_named_successors(pool, entries).await
}

/// Tags on public entries, most used first.
pub async fn tags(pool: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"SELECT t.tag, COUNT(*) AS "count!: i64" FROM entry_tags t
           JOIN entries e ON e.seq = t.entry_seq
           WHERE e.status = 'public'
             AND NOT EXISTS (SELECT 1 FROM entries n WHERE n.previous_seq = e.seq AND n.status = 'public')
           GROUP BY t.tag ORDER BY 2 DESC, t.tag"#
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.tag, row.count)).collect())
}

/// Turns free text into an FTS5 query that matches any of its words, each quoted so a
/// reader's text is never read as query syntax. Agents ask in sentences, and bm25
/// ranks entries with more of the words, and rarer ones, first. `None` when it has no
/// words. The words are the index tokenizer's terms, each once (`search::terms`), so
/// each is one term SQLite looks up; text past [`MAX_QUERY_CHARS`] or with more than
/// [`MAX_QUERY_WORDS`] of them is refused, since their number is the search's cost.
pub fn fts_query(text: &str) -> Result<Option<String>, QueryTooLong> {
    let chars = text.chars().count();
    if chars > MAX_QUERY_CHARS {
        return Err(QueryTooLong::Chars(chars));
    }
    let terms = crate::search::terms(text);
    if terms.len() > MAX_QUERY_WORDS {
        return Err(QueryTooLong::Words(terms.len()));
    }
    let quoted: Vec<String> = terms.iter().map(|term| format!("\"{term}\"")).collect();
    Ok((!quoted.is_empty()).then(|| quoted.join(" OR ")))
}

/// The most distinct words a search's text may hold.
pub const MAX_QUERY_WORDS: usize = 50;
/// The most characters a search's text may hold.
pub const MAX_QUERY_CHARS: usize = 500;

/// A search's text past a limit, with how much it held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueryTooLong {
    #[error("{0} words")]
    Words(usize),
    #[error("{0} characters")]
    Chars(usize),
}

/// The live version that replaced entry `seq`, if any: its ID and status. A rejected,
/// withdrawn or removed version doesn't count.
pub async fn successor(
    pool: &SqlitePool,
    seq: i64,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let row = sqlx::query!(
        "SELECT id, status FROM entries
         WHERE previous_seq = ? AND status NOT IN ('rejected', 'withdrawn', 'removed')",
        seq
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| (row.id, row.status)))
}

/// The entry each of `names` names as a slug of `account_id`'s: the latest public
/// version of the chain the slug was given to, for those that have one. One
/// statement whatever `names` holds, since an entry's text sets how many there are:
/// it reads the account's slugs, which the account's own entries bound.
pub async fn public_by_slugs(
    pool: &SqlitePool,
    account_id: &str,
    names: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>, sqlx::Error> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query!(
        r#"WITH RECURSIVE chain(slug, seq) AS (
               SELECT slug, entry_seq FROM slugs WHERE account_id = ?1
               UNION ALL
               SELECT c.slug, e.seq FROM entries e JOIN chain c ON e.previous_seq = c.seq
           )
           -- With MAX, SQLite takes `id` from the row that holds the largest seq.
           SELECT c.slug AS "slug!", e.id AS "id!", MAX(e.seq) AS "seq!: i64"
           FROM entries e JOIN chain c ON c.seq = e.seq
           WHERE e.status = 'public' GROUP BY c.slug"#,
        account_id
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|row| names.contains(&row.slug))
        .map(|row| (row.slug, row.id))
        .collect())
}

/// Whether `id` names a public entry, or any entry of `account_id`'s.
pub async fn public_or_own(
    pool: &SqlitePool,
    account_id: &str,
    id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM entries
               WHERE id = ? AND (status = 'public' OR account_id = ?)) AS "found!: bool""#,
        id,
        account_id
    )
    .fetch_one(pool)
    .await
}

/// Whether `account_id` has given out `slug`.
pub async fn slug_taken(
    pool: &SqlitePool,
    account_id: &str,
    slug: &str,
) -> Result<bool, sqlx::Error> {
    let found = sqlx::query_scalar!(
        "SELECT 1 AS found FROM slugs WHERE account_id = ? AND slug = ?",
        account_id,
        slug
    )
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// Whether `account_id` has declared run `run_id`.
pub async fn run_declared(
    pool: &SqlitePool,
    account_id: &str,
    run_id: &str,
) -> Result<bool, sqlx::Error> {
    Ok(run_declaration(pool, account_id, run_id).await?.is_some())
}

/// The declaration of `account_id`'s run `run_id` (a JSON object, as its batch sent
/// it), or `None` when the account has declared no such run.
pub async fn run_declaration(
    pool: &SqlitePool,
    account_id: &str,
    run_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT declaration FROM runs WHERE account_id = ? AND id = ?",
        account_id,
        run_id
    )
    .fetch_optional(pool)
    .await
}

/// The runs an entry uses, each with its description once every entry using it is
/// public ([`run_description`]), or `None` before then.
pub async fn entry_runs(
    pool: &SqlitePool,
    id: &str,
) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    let runs = sqlx::query!(
        "SELECT account_id, run_id FROM entry_runs
         WHERE entry_seq = (SELECT seq FROM entries WHERE id = ?) ORDER BY run_id",
        id
    )
    .fetch_all(&mut *connection)
    .await?;
    let mut described = Vec::new();
    for run in runs {
        let description = run_description(&mut connection, &run.account_id, &run.run_id).await?;
        described.push((run.run_id, description));
    }
    Ok(described)
}

/// The description of `account_id`'s run `run_id` once every entry using it is
/// public (design.md, Agent interface), and `None` before then or with no such run.
/// A run's description is author text, shown only once no hidden entry uses it. A
/// version withdrawn while public was public, so it doesn't hide the description
/// again from the entries still public.
pub async fn run_description(
    connection: &mut sqlx::SqliteConnection,
    account_id: &str,
    run_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let declaration = sqlx::query_scalar!(
        "SELECT r.declaration FROM runs r WHERE r.account_id = ?1 AND r.id = ?2
           AND NOT EXISTS (
               SELECT 1 FROM entry_runs other JOIN entries x ON x.seq = other.entry_seq
               WHERE other.account_id = ?1 AND other.run_id = ?2 AND x.status != 'public'
                 AND NOT (x.status = 'withdrawn'
                          AND EXISTS (SELECT 1 FROM withdrawal_notices n
                                      WHERE n.entry_seq = x.seq)))",
        account_id,
        run_id
    )
    .fetch_optional(&mut *connection)
    .await?;
    Ok(declaration.map(|declaration| {
        serde_json::from_str::<serde_json::Value>(&declaration)
            .ok()
            .and_then(|run| run["description"].as_str().map(str::to_string))
            .unwrap_or_default()
    }))
}

/// Stores a batch and returns its row number and ID.
pub async fn insert_batch(
    transaction: &mut sqlx::SqliteConnection,
    account_id: &str,
) -> Result<(i64, String), sqlx::Error> {
    let id = ids::new_id();
    let created_at = now();
    let seq = sqlx::query_scalar!(
        r#"INSERT INTO batches (id, account_id, created_at) VALUES (?, ?, ?)
           RETURNING seq AS "seq!: i64""#,
        id,
        account_id,
        created_at
    )
    .fetch_one(&mut *transaction)
    .await?;
    Ok((seq, id))
}

/// Stores a run a batch declares, as the batch sent it.
pub async fn insert_run(
    transaction: &mut sqlx::SqliteConnection,
    account_id: &str,
    run_id: &str,
    declaration: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO runs (account_id, id, declaration) VALUES (?, ?, ?)",
        account_id,
        run_id,
        declaration
    )
    .execute(&mut *transaction)
    .await?;
    Ok(())
}

/// A batch's pending members, if `account_id` made it.
pub async fn batch_members(
    pool: &SqlitePool,
    batch_id: &str,
    account_id: &str,
) -> Result<Option<Vec<i64>>, sqlx::Error> {
    let batch = sqlx::query_scalar!(
        r#"SELECT seq AS "seq!: i64" FROM batches WHERE id = ? AND account_id = ?"#,
        batch_id,
        account_id
    )
    .fetch_optional(pool)
    .await?;
    let Some(batch_seq) = batch else {
        return Ok(None);
    };
    let members = sqlx::query_scalar!(
        r#"SELECT seq AS "seq!: i64" FROM entries WHERE batch_seq = ? AND status = 'pending'"#,
        batch_seq
    )
    .fetch_all(pool)
    .await?;
    Ok(Some(members))
}

/// Counts one unusable screening reply against an entry still being screened.
pub async fn count_screen_attempt(pool: &SqlitePool, seq: i64) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE entries SET screen_attempts = screen_attempts + 1
         WHERE seq = ? AND status = 'screening'",
        seq
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Entry `seq`'s status.
pub async fn status(pool: &SqlitePool, seq: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!("SELECT status FROM entries WHERE seq = ?", seq)
        .fetch_optional(pool)
        .await
}

/// Each member of batch `batch_id` and its status, in order.
pub async fn batch_statuses(
    pool: &SqlitePool,
    batch_id: &str,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows = sqlx::query!(
        "SELECT e.id, e.status FROM entries e JOIN batches b ON b.seq = e.batch_seq
         WHERE b.id = ? ORDER BY e.seq",
        batch_id
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.id, row.status)).collect())
}

/// The slug a chain of versions has: the slug given to its first entry, if any.
pub async fn chain_slug(pool: &SqlitePool, seq: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"WITH RECURSIVE chain(seq, previous) AS (
               SELECT seq, previous_seq FROM entries WHERE seq = ?
               UNION ALL
               SELECT e.seq, e.previous_seq FROM entries e JOIN chain c ON e.seq = c.previous
           )
           SELECT s.slug AS "slug!" FROM slugs s JOIN chain c ON s.entry_seq = c.seq LIMIT 1"#,
        seq
    )
    .fetch_optional(pool)
    .await
}

/// The ID and declaration (a JSON object, as its batch sent it) of each run entry
/// `seq` uses, once each however often the entry names it, in ID order.
pub async fn run_declarations(
    pool: &SqlitePool,
    seq: i64,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let rows = sqlx::query!(
        "SELECT DISTINCT r.id, r.declaration FROM entry_runs er
         JOIN runs r ON r.account_id = er.account_id AND r.id = er.run_id
         WHERE er.entry_seq = ? ORDER BY r.id",
        seq
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, row.declaration))
        .collect())
}

/// The IDs of the entries that use a run, in order.
pub async fn run_entries(
    pool: &SqlitePool,
    account_id: &str,
    run_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT e.id FROM entry_runs er JOIN entries e ON e.seq = er.entry_seq
         WHERE er.account_id = ? AND er.run_id = ? ORDER BY e.seq",
        account_id,
        run_id
    )
    .fetch_all(pool)
    .await
}

/// Stores the verdict screening reached on an entry still in `screening` that has none.
pub async fn store_verdict(
    pool: &SqlitePool,
    seq: i64,
    verdict: &Verdict,
) -> Result<(), sqlx::Error> {
    let (name, note, reasons, doubt, review_reason) = match verdict {
        Verdict::Pass { note, hazard_doubt } => {
            ("pass", note.clone(), None, hazard_doubt.clone(), None)
        }
        Verdict::Reject { reasons } => (
            "reject",
            None,
            Some(serde_json::json!(reasons).to_string()),
            None,
            None,
        ),
        Verdict::Review { why } => {
            // `why` names a hazard's kind, never its passage, so it may go in the log
            // and on the owner's page. It may quote an attached file's path, an
            // archive member's name, or the model API's reason for refusing a
            // request, cut short; the page escapes it.
            tracing::info!(seq, why, "an entry goes to review");
            ("review", None, None, None, Some(why.clone()))
        }
    };
    sqlx::query!(
        "UPDATE entries SET screen_verdict = ?, screening_note = ?, rejection_reasons = ?,
             hazard_doubt = ?, review_reason = ?
         WHERE seq = ? AND status = 'screening' AND screen_verdict IS NULL",
        name,
        note,
        reasons,
        doubt,
        review_reason,
        seq
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Rejects an entry in screening, review, held or frozen, with `reasons` (a JSON
/// array) when it has none of its own, and gives back the slug it took, so its
/// author can submit again with it. An entry rejected before it was screened, as its
/// batch's other members are, frozen ones included, also gives back its allowance
/// (design.md, Agent interface).
pub async fn reject(pool: &SqlitePool, seq: i64, reasons: Option<&str>) -> Result<(), sqlx::Error> {
    let mut transaction = crate::db::write_tx(pool).await?;
    let unscreened = sqlx::query_scalar!(
        r#"SELECT 1 AS "one!: i64" FROM entries
           WHERE seq = ? AND (status = 'frozen'
               OR (status = 'screening' AND screen_verdict IS NULL))"#,
        seq
    )
    .fetch_optional(&mut *transaction)
    .await?;
    if unscreened.is_some() {
        allowance::give_back(&mut transaction, seq).await?;
    }
    sqlx::query!(
        "UPDATE entries SET status = 'rejected', screen_verdict = 'reject',
             rejection_reasons = COALESCE(?, rejection_reasons)
         WHERE seq = ? AND status IN ('screening', 'review', 'held', 'frozen')",
        reasons,
        seq
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query!("DELETE FROM slugs WHERE entry_seq = ?", seq)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

/// Moves an entry whose verdict is review out of screening, to the owner's queue.
pub async fn to_review(pool: &SqlitePool, seq: i64) -> Result<(), sqlx::Error> {
    // It joins the review queue one place behind its account's last entry there, as
    // `start_screening` places it in the screening queue.
    sqlx::query!(
        "UPDATE entries SET status = 'review',
             queue_position = 1 + COALESCE((
                 SELECT MAX(w.queue_position) FROM entries w
                 WHERE w.account_id = entries.account_id
                   AND w.status IN ('review', 'held')), 0)
         WHERE seq = ? AND status = 'screening' AND screen_verdict = 'review'",
        seq
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Puts the account that wrote entry `seq` under the review guard: the owner held or
/// rejected one of its entries (the guard trips on that, not on reaching review).
async fn guard_author(
    transaction: &mut sqlx::SqliteConnection,
    seq: i64,
) -> Result<(), sqlx::Error> {
    let account = sqlx::query_scalar!("SELECT account_id FROM entries WHERE seq = ?", seq)
        .fetch_one(&mut *transaction)
        .await?;
    crate::accounts::guard(transaction, &account).await
}

/// The owner releases a frozen entry back to screening, as if its hold had just
/// ended; it keeps its allowance day. False if it wasn't frozen.
pub async fn release_frozen(pool: &SqlitePool, seq: i64) -> Result<bool, sqlx::Error> {
    Ok(to_screening(pool, seq, "frozen", None).await?.is_some())
}

/// The owner fails a frozen entry with `reasons` (a JSON array), as a review
/// rejection does, but without guarding its account: it was frozen for its invite
/// code, not its text (the owner's decision, 2026-11-06). It was never screened, so
/// it gives back its allowance. False if it wasn't frozen.
pub async fn reject_frozen(
    pool: &SqlitePool,
    seq: i64,
    reasons: &str,
) -> Result<bool, sqlx::Error> {
    let mut transaction = crate::db::write_tx(pool).await?;
    let done = sqlx::query!(
        "UPDATE entries SET status = 'screening', screen_verdict = 'reject',
             rejection_reasons = ?
         WHERE seq = ? AND status = 'frozen'",
        reasons,
        seq
    )
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    allowance::give_back(&mut transaction, seq).await?;
    transaction.commit().await?;
    Ok(true)
}

/// Holds an entry in review until a vendor fixes the hole, and guards its account.
/// False if it wasn't in review.
pub async fn hold(pool: &SqlitePool, seq: i64) -> Result<bool, sqlx::Error> {
    let mut transaction = crate::db::write_tx(pool).await?;
    let done = sqlx::query!(
        "UPDATE entries SET status = 'held' WHERE seq = ? AND status = 'review'",
        seq
    )
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    guard_author(&mut transaction, seq).await?;
    transaction.commit().await?;
    Ok(true)
}

/// The owner passes an entry in review or held: it goes back to `screening` with a
/// pass, for the queue to place with its batch. False if it was in neither.
pub async fn owner_pass(pool: &SqlitePool, seq: i64) -> Result<bool, sqlx::Error> {
    let done = sqlx::query!(
        "UPDATE entries SET status = 'screening', screen_verdict = 'pass'
         WHERE seq = ? AND status IN ('review', 'held')",
        seq
    )
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The owner fails an entry in review or held with `reasons` (a JSON array): it goes
/// back to `screening` with a rejection, for the queue to send its whole batch back,
/// and its account is guarded. False if it was in neither.
pub async fn owner_reject(pool: &SqlitePool, seq: i64, reasons: &str) -> Result<bool, sqlx::Error> {
    let mut transaction = crate::db::write_tx(pool).await?;
    let done = sqlx::query!(
        "UPDATE entries SET status = 'screening', screen_verdict = 'reject',
             rejection_reasons = ?
         WHERE seq = ? AND status IN ('review', 'held')",
        reasons,
        seq
    )
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    guard_author(&mut transaction, seq).await?;
    transaction.commit().await?;
    Ok(true)
}

/// An entry that passed although the screen doubted it holds a hazard.
pub struct Doubted {
    pub id: String,
    pub status: String,
    pub source: String,
    pub doubt: String,
}

/// Every entry that passed with a hazard doubt the owner hasn't marked seen, oldest
/// first.
pub async fn doubted(pool: &SqlitePool) -> Result<Vec<Doubted>, sqlx::Error> {
    sqlx::query_as!(
        Doubted,
        r#"SELECT id, status, source, hazard_doubt AS "doubt!"
           FROM entries
           WHERE hazard_doubt IS NOT NULL AND hazard_doubt_seen_at IS NULL
             AND status NOT IN ('withdrawn', 'removed')
           ORDER BY seq"#
    )
    .fetch_all(pool)
    .await
}

/// Takes entry `id` off the owner's list of doubted entries. False if it wasn't on it.
pub async fn mark_doubt_seen(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let at = now();
    let done = sqlx::query!(
        "UPDATE entries SET hazard_doubt_seen_at = ?
         WHERE id = ? AND hazard_doubt IS NOT NULL AND hazard_doubt_seen_at IS NULL",
        at,
        id
    )
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// An entry as the owner's pages show it: one waiting on the owner, in `review`,
/// `held` or `frozen`, or, on its own admin page, any entry.
pub struct OwnerEntry {
    pub seq: i64,
    pub id: String,
    pub status: String,
    pub source: String,
    pub account_id: String,
    pub display_name: Option<String>,
    pub github_login: Option<String>,
    pub submitted_at: String,
    pub batch_id: Option<String>,
    /// Why the screen sent it to review; `None` for entries from before reasons
    /// were kept.
    pub review_reason: Option<String>,
}

/// Every entry in `review`, `held` or `frozen`, oldest submission first.
pub async fn undecided(pool: &SqlitePool) -> Result<Vec<OwnerEntry>, sqlx::Error> {
    owner_entries(pool, None).await
}

/// Entry `id`, whatever its status, for its admin page.
pub async fn for_owner(pool: &SqlitePool, id: &str) -> Result<Option<OwnerEntry>, sqlx::Error> {
    Ok(owner_entries(pool, Some(id)).await?.pop())
}

/// Entry `id`, or with `None` every entry in `review`, `held` or `frozen`, in the
/// queue's order.
async fn owner_entries(
    pool: &SqlitePool,
    id: Option<&str>,
) -> Result<Vec<OwnerEntry>, sqlx::Error> {
    sqlx::query_as!(
        OwnerEntry,
        r#"SELECT e.seq AS "seq!: i64", e.id, e.status, e.source, e.account_id,
                  a.display_name, h.login AS "github_login?: String", e.submitted_at, b.id AS "batch_id?", e.review_reason
           FROM entries e JOIN authors a ON a.id = e.account_id
         LEFT JOIN github_handles h ON h.account_id = e.account_id
           LEFT JOIN batches b ON b.seq = e.batch_seq
           WHERE (?1 IS NULL AND e.status IN ('review', 'held', 'frozen')) OR e.id = ?1
           ORDER BY e.queue_position, e.submitted_at, e.seq"#,
        id
    )
    .fetch_all(pool)
    .await
}

/// Another version of an entry's chain, as its admin page lists it.
pub struct ChainVersion {
    pub id: String,
    pub status: String,
}

/// Every other version of entry `seq`'s chain, oldest first: those it descends from,
/// and every version descending from the chain's first, forks included, of any
/// status.
pub async fn other_versions(pool: &SqlitePool, seq: i64) -> Result<Vec<ChainVersion>, sqlx::Error> {
    sqlx::query_as!(
        ChainVersion,
        r#"WITH RECURSIVE
             up(seq, previous_seq) AS (
               SELECT seq, previous_seq FROM entries WHERE seq = ?1
               UNION ALL
               SELECT e.seq, e.previous_seq FROM entries e JOIN up ON e.seq = up.previous_seq),
             down(seq) AS (
               SELECT seq FROM up WHERE previous_seq IS NULL
               UNION
               SELECT e.seq FROM entries e JOIN down ON e.previous_seq = down.seq)
           SELECT id, status FROM entries
           WHERE seq IN (SELECT seq FROM down) AND seq != ?1
           ORDER BY seq"#,
        seq
    )
    .fetch_all(pool)
    .await
}

/// Whether another member of entry `seq`'s batch has been rejected, so publishing
/// `seq` would send it back with its batch.
pub async fn batch_failed(pool: &SqlitePool, seq: i64) -> Result<bool, sqlx::Error> {
    let failed = sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM entries e JOIN entries m ON m.batch_seq = e.batch_seq
               WHERE e.seq = ? AND m.seq != e.seq AND m.screen_verdict = 'reject'
           ) AS "failed!: bool""#,
        seq
    )
    .fetch_one(pool)
    .await?;
    Ok(failed)
}

/// How many entries wait in `screening` without a verdict, and when the oldest of them
/// was submitted.
pub async fn waiting_to_screen(pool: &SqlitePool) -> Result<(i64, Option<String>), sqlx::Error> {
    let row = sqlx::query!(
        r#"SELECT COUNT(*) AS "count!: i64", MIN(submitted_at) AS "oldest: String"
           FROM entries WHERE status = 'screening' AND screen_verdict IS NULL"#
    )
    .fetch_one(pool)
    .await?;
    Ok((row.count, row.oldest))
}

/// Whether entry `seq` cites an attachment set.
pub async fn has_attachments(pool: &SqlitePool, seq: i64) -> Result<bool, sqlx::Error> {
    let set = sqlx::query_scalar!("SELECT attachment_set_seq FROM entries WHERE seq = ?", seq)
        .fetch_optional(pool)
        .await?;
    Ok(set.flatten().is_some())
}

/// The seq of entry `id`, whatever its status.
pub async fn seq_of(pool: &SqlitePool, id: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar!(r#"SELECT seq AS "seq!: i64" FROM entries WHERE id = ?"#, id)
        .fetch_optional(pool)
        .await
}

/// One of an account's entries, as `GET /entries/mine` lists it.
pub struct Mine {
    pub id: String,
    pub status: String,
    /// Its chain's slug, while the account holds it.
    pub slug: Option<String>,
    pub title: Option<String>,
    pub code: Option<String>,
}

/// Whether the `code` link `code` lies in the repo at `repo`: it is that URL, or goes
/// on from it with a path, query or fragment, ignoring case.
fn in_repo(code: &str, repo: &str) -> bool {
    let code = code.to_lowercase();
    let repo = repo.to_lowercase();
    code.strip_prefix(&repo)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// `account_id`'s entries, newest first, those the owner removed included, at
/// `offset` and at most `limit` of them; with `repo`, only those whose `code` link
/// lies in that repo. The link is read from each entry's text, so a repo filter
/// reads every entry whose text holds the repo's URL, and pages after.
pub async fn mine(
    pool: &SqlitePool,
    account_id: &str,
    repo: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Mine>, sqlx::Error> {
    // SQLite reads a negative LIMIT as none.
    let (rows_limit, rows_offset) = if repo.is_some() {
        (-1, 0)
    } else {
        (limit, offset)
    };
    let needle = repo.map(str::to_lowercase);
    let rows = sqlx::query!(
        r#"SELECT seq AS "seq!: i64", id, status, source FROM entries
           WHERE account_id = ?1
             AND (?2 IS NULL OR instr(lower(source), ?2) > 0)
           ORDER BY seq DESC LIMIT ?3 OFFSET ?4"#,
        account_id,
        needle,
        rows_limit,
        rows_offset
    )
    .fetch_all(pool)
    .await?;
    let mut listed = Vec::new();
    for row in rows {
        let fields = analyze(&row.source).fields;
        if let Some(repo) = repo
            && !fields
                .code
                .as_deref()
                .is_some_and(|code| in_repo(code, repo))
        {
            continue;
        }
        listed.push(Mine {
            slug: chain_slug(pool, row.seq).await?,
            id: row.id,
            status: row.status,
            title: fields.title,
            code: fields.code,
        });
    }
    if repo.is_some() {
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        let take = usize::try_from(limit).unwrap_or(usize::MAX);
        listed = listed.into_iter().skip(skip).take(take).collect();
    }
    Ok(listed)
}
