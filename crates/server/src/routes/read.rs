//! Reading: `/e/<id>`, `/search`, `/cards.txt` and `/tags` (design.md, Agent interface).

use analyzer::{
    ANALYZER_VERSION, Claim, Kind, Outcome, Reference, Results, Stage, Vocabulary, analyze,
    row_note,
};
use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use analyzer::render_card;
use axum::http::HeaderMap;
use std::collections::BTreeMap;

use crate::auth::{TokenAccount, optional_token_account};
use crate::entries::{self, Filters, MAX_QUERY_CHARS, MAX_QUERY_WORDS, Order, PublicEntry};
use crate::error::AppError;
use crate::limits::ClientIp;
use crate::link_checks::{self, LinkFlags};
use crate::markdown;
use crate::pages::{
    Drawer, EntryPage, FileView, SearchPage, SeriesBlock, Stamp, WithdrawnPage, fields_above, page,
};
use crate::preview::Preview;
use crate::reads;
use crate::respond::{
    CONTACT, DELIMITER, Format, Reading, author_name, card_and_warnings, echoed, json_name,
    one_line, wants_page,
};
use crate::routes::account::optional_session_account;
use crate::{AppState, allowance, attachments, deletion, notices, time, warnings};
use crate::{search_log, series};
use analyzer::slug_references;
use url::Url;

/// `GET /e/<id>`: the entry as plain text, as JSON when asked, or as a page for a
/// browser. `/e/<id>.txt` is the plain text for every client, so a person can read
/// the entry as agents do.
pub async fn entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: Method,
    ip: ClientIp,
    headers: HeaderMap,
    format: Format,
) -> Result<Response, AppError> {
    let Reading {
        path: id,
        format,
        as_page,
    } = Reading::of(id, format, &headers);
    // The author's held entry first, then the public one. An entry only moves from a
    // held status to public, so this order can't miss one that publishes between the
    // two reads; the other order answered 404 for it, seen as smoke.rs's eval tests
    // failing when the screen published an entry they were polling.
    let account = optional_token_account(&headers, &state).await?;
    match own_entry(&state, &id, account.as_ref(), format).await {
        Err(AppError::NotFound) => {}
        shown => return shown,
    }
    let Some(entry) = entries::public_entry(&state.pool, &id).await? else {
        if let Some(notice) = notices::notice(&state.pool, &id).await? {
            return Ok(notice_reply(&notice, format, as_page));
        }
        // The account that deleted it is told when; anyone else, nothing.
        if let Some(account) = &account
            && let Some(at) = deletion::deleted_entry(&state.pool, &account.id, &id).await?
        {
            return Err(AppError::Gone(format!("entry {id} was deleted at {at}")));
        }
        return Err(AppError::NotFound);
    };
    if method == Method::GET {
        count_read(&state, &headers, &ip, account.as_ref(), &entry).await;
    }
    let analysis = analyze(&entry.source);
    let notes: Vec<String> = match &analysis.results {
        Results::Read(table) => table.rows.iter().map(row_note).collect(),
        Results::NotRead(_) => Vec::new(),
    };
    // `slug:<name>` references resolve here, at read time (design.md, Agent
    // interface), to the latest public entry with that slug in the author's account.
    let links = entries::public_by_slugs(
        &state.pool,
        &entry.account_id,
        &slug_references(&entry.source),
    )
    .await?;
    let card = entry.card_from(&analysis);
    let runs = entries::entry_runs(&state.pool, &entry.id).await?;
    let cited = shown_series(&state, entry.seq).await?;
    let mut text = format!(
        "id: {}\nstatus: public\nanalyzer: v{ANALYZER_VERSION}\nsubmitted: {}\npublished: {}\nauthor: account {}, {}{}\n",
        entry.id,
        entry.submitted_at,
        entry.published_at.as_deref().unwrap_or(""),
        entry.account_id,
        // The handle is the server's, so it comes before the name, as on the card.
        entry
            .github_login
            .as_deref()
            .map(|login| format!("{}, ", entries::github_handle(login)))
            .unwrap_or_default(),
        author_name(entry.display_name.as_deref())
    );
    if let Some(previous) = &entry.previous_id {
        text.push_str(&format!("previous: {previous}\n"));
    }
    if let Some(newer) = &entry.superseded_by {
        text.push_str(&format!("superseded_by: {newer}\n"));
    }
    // Series IDs are the server's and anchors are checked to `[a-z0-9_-]`, so the
    // cite can't forge a line.
    if let Some(cited) = &cited {
        text.push_str(&format!("series: {}\n", cited.cite.text()));
        if cited.shown.is_none() {
            text.push_str("series_description: not public\n");
        }
    }
    // Slug names are author text, but only ones made of [A-Za-z0-9._-] are read, so
    // they can't forge a line.
    for (name, id) in &links {
        text.push_str(&format!("link: slug:{name} = {id}\n"));
    }
    // A run's description and its list of entries become public together, once every
    // entry using it is. The description is author text, so it goes below the
    // delimiter; run IDs follow the slug rule, so they can't forge a line.
    let mut run_notes = Vec::new();
    for (run, description) in &runs {
        match description {
            Some(description) => {
                let users = entries::run_entries(&state.pool, &entry.account_id, run).await?;
                text.push_str(&format!("run: {run}: entries {}\n", users.join(" ")));
                run_notes.push(format!("run: {run}: {}", one_line(description)));
            }
            None => text.push_str(&format!("run: {run}: description not public yet\n")),
        }
    }
    let mut descriptions: String = run_notes.iter().map(|note| format!("{note}\n")).collect();
    // The set's files: each path is author text, so the lines go below the delimiter.
    let set = attachments::entry_set(&state.pool, entry.seq).await?;
    let files_url = state.files_url.as_deref().unwrap_or("");
    if let Some(set) = &set {
        text.push_str(&format!(
            "attachments: {}, {} files\n",
            set.id,
            set.files.len()
        ));
        for file in &set.files {
            descriptions.push_str(&file_line(
                files_url,
                &file.sha256,
                &file.path,
                file.removed,
            ));
        }
    }
    if notes.is_empty() {
        text.push_str("rows: Results table not read\n");
    }
    for (number, note) in (1..).zip(&notes) {
        text.push_str(&format!("row {number}: {note}\n"));
    }
    let stamp = Stamp::of(&analysis.fields.outcome);
    let preview = Preview::entry(&state.public_url, &entry.id, stamp, &card);
    if as_page {
        let files = set.as_ref().map_or_else(Vec::new, |set| {
            set.files
                .iter()
                .map(|file| FileView {
                    path: one_line(&file.path),
                    href: (!file.removed).then(|| format!("{files_url}/f/{}", file.sha256)),
                })
                .collect()
        });
        return Ok(entry_page(
            &state,
            &entry,
            &analysis,
            &text,
            &links,
            EntryParts {
                notes: run_notes,
                files,
                card: &card,
                cited: cited.as_ref(),
                stamp,
                preview,
            },
        ));
    }
    // The card holds author text (the title, hypothesis, tags and more), so it goes
    // below the delimiter with the entry itself.
    text.push_str(&format!(
        "{DELIMITER}\n{descriptions}{}\n{}",
        card_and_warnings(&card, &[]),
        entry.source
    ));
    if let Some(CitedSeries {
        cite,
        shown: Some((title, description)),
    }) = &cited
    {
        text.push_str(&format!(
            "\n=== Series {}: {} ===\n\n{description}\n",
            cite.text(),
            one_line(title)
        ));
    }
    let json = json!({
        "id": entry.id,
        "status": "public",
        "analyzer_version": ANALYZER_VERSION,
        "submitted": entry.submitted_at,
        "published": entry.published_at,
        "previous": entry.previous_id,
        "superseded_by": entry.superseded_by,
        "author": {"display_name": json_name(entry.display_name.as_deref()), "account_id": entry.account_id},
        "row_notes": notes,
        "card": card,
        "text": entry.source,
        "series": cited.as_ref().map(|cited| json!({
            "id": cited.cite.series_id,
            "version": cited.cite.version,
            "section": cited.cite.section,
            "title": cited.shown.as_ref().map(|(title, _)| title),
            "description": cited.shown.as_ref().map(|(_, description)| description),
        })),
        "attachments": set.as_ref().map(|set| json!({
            "id": set.id,
            "files": set.files.iter().map(|file| json!({
                "path": file.path,
                "origin": file.origin,
                "repo_url": file.repo_url,
                "sha256": file.sha256,
                "bytes": file.bytes,
                "url": (!file.removed).then(|| format!("{files_url}/f/{}", file.sha256)),
                "removed": file.removed,
            })).collect::<Vec<_>>(),
        })),
    });
    Ok(preview.on(format.reply(StatusCode::OK, text, json)))
}

/// What an entry's page shows below the delimiter, besides the entry's own text.
struct EntryParts<'a> {
    /// Run descriptions, one line each.
    notes: Vec<String>,
    files: Vec<FileView>,
    card: &'a str,
    cited: Option<&'a CitedSeries>,
    stamp: Stamp,
    preview: Preview,
}

/// The public entry's page for a person: the server's fields as the plain text
/// `text` has them, the delimiter, then the card, the cited series and the entry's
/// markdown, rendered.
fn entry_page(
    state: &AppState,
    entry: &entries::PublicEntry,
    analysis: &analyzer::Analysis,
    text: &str,
    links: &BTreeMap<String, String>,
    parts: EntryParts,
) -> Response {
    let base = Url::parse(&format!("{}/e/{}", state.public_url, entry.id)).ok();
    let (front_matter, body) = analyzer::front_matter_and_body(&entry.source).unwrap_or_default();
    let body = markdown::to_html(&body, base.as_ref(), links);
    let series = parts.cited.and_then(|cited| {
        let (title, description) = cited.shown.as_ref()?;
        let href = format!("/series/{}", cited.cite.text());
        let base = Url::parse(&format!("{}{href}", state.public_url)).ok();
        let rendered = markdown::to_html(description, base.as_ref(), &BTreeMap::new());
        Some((
            SeriesBlock {
                cite: cited.cite.text(),
                href,
                title: one_line(title),
                html: rendered.html,
            },
            rendered.dropped,
        ))
    });
    let dropped = body.dropped || series.as_ref().is_some_and(|(_, dropped)| *dropped);
    page(
        StatusCode::OK,
        &EntryPage {
            id: &entry.id,
            preview: parts.preview,
            stamp: parts.stamp,
            fields: fields_above(text),
            dropped,
            title: analysis.fields.title.as_deref().map(one_line),
            notes: parts.notes,
            files: parts.files,
            card_lines: parts.card.lines().map(str::to_string).collect(),
            series: series.map(|(block, _)| block),
            front_matter,
            body: body.html,
        },
    )
}

/// The series version an entry cites, with its title and description (or the cited
/// section of it) when anyone may read that version.
struct CitedSeries {
    cite: series::EntryCite,
    shown: Option<(String, String)>,
}

/// Counts a GET of a public entry for Most read, if its client counts and its reader
/// isn't the author, an admin or a suspended account; the latest public version gets
/// the read (#107). A failure is logged, and the entry is served anyway.
async fn count_read(
    state: &AppState,
    headers: &HeaderMap,
    ip: &ClientIp,
    token: Option<&TokenAccount>,
    entry: &PublicEntry,
) {
    let Some(kind) = reads::Kind::of(headers) else {
        return;
    };
    let counted = async {
        let account = match (token, kind) {
            (Some(token), _) => Some(token.id.clone()),
            (None, reads::Kind::Page) => optional_session_account(headers, state).await?,
            (None, reads::Kind::Agent) => None,
        };
        if let Some(account) = &account
            && (account == &entry.account_id
                || !reads::counts_as_reader(&state.pool, account).await?)
        {
            return Ok(());
        }
        let latest = entries::latest_public_seq(&state.pool, entry.seq).await?;
        let reader = reads::reader(account.as_deref(), ip, headers);
        reads::record(
            &state.pool,
            &state.reads,
            latest,
            kind,
            &reader,
            time::now_utc(),
        )
        .await
    };
    if let Err(error) = counted.await {
        tracing::error!(%error, "counting a read failed");
    }
}

async fn shown_series(state: &AppState, seq: i64) -> Result<Option<CitedSeries>, AppError> {
    let Some(cite) = series::entry_cite(&state.pool, seq).await? else {
        return Ok(None);
    };
    let version = series::version(&state.pool, cite.series_seq, cite.version).await?;
    // A removed series reads as a version nobody may read yet: no public notice.
    let shown = version
        .filter(|version| version.readable && !cite.series_removed)
        .map(|version| {
            // Submission checked the section, and versions never change; should it be
            // missing anyway, the whole description is shown rather than nothing.
            let section = cite
                .section
                .as_deref()
                .and_then(|section| analyzer::description_section(&version.description, section));
            let description = section.map_or_else(|| version.description.clone(), str::to_string);
            (version.title, description)
        });
    Ok(Some(CitedSeries { cite, shown }))
}

/// A withdrawn public version's notice, for everyone: the server's fields, with when
/// it was withdrawn, then below the delimiter the author's reason once screening
/// passed it. The entry's own text isn't served.
fn notice_reply(notice: &notices::Notice, format: Format, as_page: bool) -> Response {
    let note = "its author withdrew this version, so the site no longer serves its text";
    let mut text = format!(
        "id: {}\nstatus: withdrawn\nsubmitted: {}\npublished: {}\nwithdrawn: {}\nauthor: account {}, {}{}\n",
        notice.id,
        notice.submitted_at,
        notice.published_at.as_deref().unwrap_or(""),
        notice.withdrawn_at,
        notice.account_id,
        notice
            .github_login
            .as_deref()
            .map(|login| format!("{}, ", entries::github_handle(login)))
            .unwrap_or_default(),
        author_name(notice.display_name.as_deref())
    );
    if let Some(previous) = &notice.previous_id {
        text.push_str(&format!("previous: {previous}\n"));
    }
    if let Some(newer) = &notice.superseded_by {
        text.push_str(&format!("superseded_by: {newer}\n"));
    }
    text.push_str(&format!("note: {note}\nreason: {}\n", notice.reason.line()));
    let shown = notice.reason.shown();
    if as_page {
        return page(
            StatusCode::OK,
            &WithdrawnPage {
                id: &notice.id,
                fields: fields_above(&text),
                reason: shown
                    .map(|reason| reason.lines().map(str::to_string).collect())
                    .unwrap_or_default(),
            },
        );
    }
    text.push_str(&format!("{DELIMITER}\n{}\n", shown.unwrap_or("")));
    let json = json!({
        "id": notice.id,
        "status": "withdrawn",
        "submitted": notice.submitted_at,
        "published": notice.published_at,
        "withdrawn": notice.withdrawn_at,
        "previous": notice.previous_id,
        "superseded_by": notice.superseded_by,
        "author": {
            "display_name": json_name(notice.display_name.as_deref()),
            "account_id": notice.account_id,
        },
        "note": note,
        "reason_status": notice.reason.status(),
        "reason": shown,
    });
    format.reply(StatusCode::OK, text, json)
}

/// What an entry's author reads once the archive's owner removed it: that it was
/// removed, and where to write, but not its text, which the site no longer serves.
fn removed_reply(id: &str, format: Format) -> Response {
    let note = format!(
        "the archive's owner removed this entry, so the site serves it nowhere; write to {CONTACT} about it"
    );
    let text = format!("id: {id}\nstatus: removed\nnote: {note}\n");
    let json = json!({"id": id, "status": "removed", "note": note});
    format.reply(StatusCode::OK, text, json)
}

/// An entry that isn't public, for its author's token only: a pending entry with the
/// time it publishes and its warnings, or a removed one with only that it was
/// removed. Anyone else gets the same 404 as for an
/// entry that doesn't exist.
async fn own_entry(
    state: &AppState,
    id: &str,
    account: Option<&TokenAccount>,
    format: Format,
) -> Result<Response, AppError> {
    let Some(account) = account else {
        return Err(AppError::NotFound);
    };
    let entry = entries::own_entry(&state.pool, id, &account.id)
        .await?
        .ok_or(AppError::NotFound)?;
    match entry.status.as_str() {
        "removed" => return Ok(removed_reply(&entry.id, format)),
        "pending" | "screening" | "review" | "held" | "frozen" | "rejected" => {}
        _ => return Err(AppError::NotFound),
    }
    let analysis = analyze(&entry.source);
    let notes: Vec<String> = match &analysis.results {
        Results::Read(table) => table.rows.iter().map(row_note).collect(),
        Results::NotRead(_) => Vec::new(),
    };
    let when = match entry.status.as_str() {
        "pending" => format!(
            "publish_at: {}\n",
            entry.hold_until.as_deref().unwrap_or("")
        ),
        _ => String::new(),
    };
    // Set only while its screening waits for the account's allowance.
    let screen_from =
        allowance::screen_from(&state.pool, entry.seq, time::now_utc().date()).await?;
    let mut text = format!(
        "id: {}\nstatus: {}\n{when}{}analyzer: v{ANALYZER_VERSION}\nurl: {}/e/{}\n",
        entry.id,
        entry.status,
        allowance::screen_from_lines(screen_from),
        state.public_url,
        entry.id
    );
    if let Some(previous) = &entry.previous_id {
        text.push_str(&format!("previous: {previous}\n"));
    }
    let cite = series::entry_cite(&state.pool, entry.seq).await?;
    if let Some(cite) = &cite {
        text.push_str(&format!("series: {}\n", cite.text()));
    }
    for (number, note) in (1..).zip(&notes) {
        text.push_str(&format!("row {number}: {note}\n"));
    }
    let links = link_checks::stored(&state.pool, entry.seq).await?;
    let context = LinkFlags::of(&links).on(entries::own_card_context(
        &state.pool,
        &entry.id,
        &account.id,
        &account.display_name,
        &analysis,
    )
    .await?);
    let card = render_card(&analysis, &context);
    let warnings = warnings::entry_warnings(
        &state.pool,
        &account.id,
        entry.seq,
        &entry.source,
        &analysis,
        &links,
    )
    .await?;
    // A model wrote the reasons from the entry, so they are author text.
    let reasons: Vec<String> = entry
        .rejection_reasons
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let mut reason_lines: String = reasons
        .iter()
        .map(|reason| format!("reason: {}\n", one_line(reason)))
        .collect();
    // Its attached files, as the public page will list them.
    let files_url = state.files_url.as_deref().unwrap_or("");
    for file in attachments::entry_files(&state.pool, entry.seq).await? {
        reason_lines.push_str(&file_line(
            files_url,
            &file.sha256,
            &file.path,
            file.removed,
        ));
    }
    text.push_str(&format!(
        "{DELIMITER}\n{reason_lines}{}\n{}",
        card_and_warnings(&card, &warnings),
        entry.source
    ));
    let json = json!({
        "id": entry.id,
        "status": entry.status,
        "publish_at": entry.hold_until,
        "screen_from": screen_from.map(allowance::day_text),
        "analyzer_version": ANALYZER_VERSION,
        "row_notes": notes,
        "card": card,
        "warnings": warnings,
        "reasons": reasons,
        "text": entry.source,
        "series": cite.as_ref().map(series::EntryCite::text),
    });
    Ok(format.reply(StatusCode::OK, text, json))
}

/// An attached file's line on an entry's page, below the delimiter since its path is
/// author text: its URL on the files host, or, once the archive's owner removed it,
/// a line of its own that holds no URL.
fn file_line(files_url: &str, sha256: &str, path: &str, removed: bool) -> String {
    if removed {
        format!("removed_file: {}\n", one_line(path))
    } else {
        format!("file: {files_url}/f/{sha256} {}\n", one_line(path))
    }
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    outcome: Option<String>,
    kind: Option<String>,
    stage: Option<String>,
    tag: Option<String>,
    model: Option<String>,
    row_model: Option<String>,
    row_claim: Option<String>,
    cites: Option<String>,
    limit: Option<i64>,
    page: Option<i64>,
}

pub(crate) const DEFAULT_LIMIT: i64 = 20;
pub(crate) const MAX_LIMIT: i64 = 100;

pub async fn search(
    State(state): State<AppState>,
    Query(mut query): Query<SearchQuery>,
    headers: HeaderMap,
    ClientIp(client, _): ClientIp,
    format: Format,
) -> Result<Response, AppError> {
    let as_page = wants_page(&headers);
    // The page's search is a plain box: it doesn't filter by outcome, which only
    // agents' searches do (#107).
    if as_page {
        query.outcome = None;
    }
    let filters = Filters {
        words: search_words(query.q.as_deref())?,
        outcome: known::<Outcome>("outcome", query.outcome.as_deref())?,
        kind: known::<Kind>("kind", query.kind.as_deref())?,
        stage: known::<Stage>("stage", query.stage.as_deref())?,
        tag: query.tag.clone().filter(|tag| !tag.is_empty()),
        model: query.model.clone().filter(|model| !model.is_empty()),
        row_model: query.row_model.clone().filter(|model| !model.is_empty()),
        row_claim: known::<Claim>("row_claim", query.row_claim.as_deref())?,
        cites: cited_key(query.cites.as_deref())?,
        without_admins: false,
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let page_number = query.page.unwrap_or(1).max(1);
    let offset = (page_number - 1).saturating_mul(limit);
    // Only words make a search costly, so only a search with words takes a place.
    let place = match filters.words {
        Some(_) => Some(state.searches.place(&client)?),
        None => None,
    };
    let pool = state.pool.clone();
    // One more than a page, to know whether another page follows.
    let search =
        async move { entries::search(&pool, &filters, Order::Newest, limit + 1, offset).await };
    let mut found = match place {
        Some(place) => place.run(search).await?,
        None => search.await?,
    };
    let more = found.cut_to(limit);
    // Later pages continue the same search (#45).
    if page_number == 1
        && let Err(error) = search_log::record(
            &state.pool,
            &query.logged_query(),
            found.total,
            search_log::client(&headers).as_deref(),
            time::now_utc(),
        )
        .await
    {
        tracing::error!(%error, "logging a search failed");
    }
    let preview = Preview::site(&state.public_url, "/search");
    if as_page {
        let words = query.q.as_deref().unwrap_or("");
        return Ok(page(
            StatusCode::OK,
            &SearchPage {
                preview,
                title: echoed(words),
                drawer: Drawer::new(None, words, &found),
                previous: (page_number > 1).then(|| query.page_href(page_number - 1)),
                next: more.then(|| query.page_href(page_number + 1)),
            },
        ));
    }
    let cards: Vec<(String, String)> = found
        .entries
        .iter()
        .map(|entry| (entry.id.clone(), entry.card()))
        .collect();
    let text = if cards.is_empty() {
        "no results\n".to_string()
    } else {
        cards_text(cards.iter().map(|(_, card)| card.as_str()))
    };
    let json = json!({
        "results": cards.iter().map(|(id, card)| json!({"id": id, "card": card})).collect::<Vec<_>>(),
    });
    Ok(preview.on(format.reply(StatusCode::OK, text, json)))
}

impl SearchQuery {
    /// `q` and every filter given, form-encoded in a fixed order, without the paging.
    fn logged_query(&self) -> String {
        self.encoded().finish()
    }

    /// The URL of page `number` of these results, with every filter kept.
    fn page_href(&self, number: i64) -> String {
        let mut query = self.encoded();
        if let Some(limit) = self.limit {
            query.append_pair("limit", &limit.to_string());
        }
        query.append_pair("page", &number.to_string());
        format!("/search?{}", query.finish())
    }

    fn encoded(&self) -> url::form_urlencoded::Serializer<'static, String> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in [
            ("q", &self.q),
            ("outcome", &self.outcome),
            ("kind", &self.kind),
            ("stage", &self.stage),
            ("tag", &self.tag),
            ("model", &self.model),
            ("row_model", &self.row_model),
            ("row_claim", &self.row_claim),
            ("cites", &self.cites),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                query.append_pair(name, value);
            }
        }
        query
    }
}

/// `q` as the full-text query it asks for, or the refusal of one past search's
/// limits, which says both and how much `q` held.
fn search_words(q: Option<&str>) -> Result<Option<String>, AppError> {
    entries::fts_query(q.unwrap_or("")).map_err(|held| {
        AppError::BadRequest(format!(
            "`q` holds {held}; a search takes at most {MAX_QUERY_WORDS} words and at most {MAX_QUERY_CHARS} characters, so keep the words that name the experiment and use the filters for the rest"
        ))
    })
}

/// A filter value checked against the field's vocabulary. Empty means no filter.
fn known<T: Vocabulary>(name: &str, value: Option<&str>) -> Result<Option<T>, AppError> {
    match value.filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => T::parse(value)
            .map(Some)
            .ok_or_else(|| {
                AppError::BadRequest(format!(
                    "`{name}={}` is not a value the server knows; see docs for {} (a null result is `no_effect`)",
                    echoed(value),
                    T::FIELD
                ))
            }),
    }
}

/// The key `cites=` asks for. A value in no form a reference takes is refused rather
/// than matching nothing, which would read as "nobody followed it up"; so is a slug,
/// which names an entry only within its own account.
fn cited_key(value: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match Reference::parse(value) {
        Some(Reference::Slug(_)) => Err(AppError::BadRequest(format!(
            "`cites={}` names a slug, which names an entry only within its author's account; use the entry's ID",
            echoed(value)
        ))),
        Some(reference) => Ok(Some(reference.key())),
        None => Err(AppError::BadRequest(format!(
            "`cites={}` isn't a form the server reads; give an entry ID, `arXiv:<id>`, a DOI or a URL",
            echoed(value)
        ))),
    }
}

/// Cards separated by blank lines.
fn cards_text<'a>(cards: impl Iterator<Item = &'a str>) -> String {
    cards.map(|card| format!("{card}\n\n")).collect()
}

pub async fn cards(State(state): State<AppState>) -> Result<String, AppError> {
    let entries = entries::all_public(&state.pool).await?;
    let cards: Vec<String> = entries.iter().map(|entry| entry.card()).collect();
    Ok(cards_text(cards.iter().map(String::as_str)))
}

/// The tags in use, each line its count and then the tag, so every line starts with
/// the server's words. Only a tag the format takes is listed: one stored before the
/// analyzer skipped the others can't add a line or carry text nobody sees.
pub async fn tags(State(state): State<AppState>, format: Format) -> Result<Response, AppError> {
    let mut tags = entries::tags(&state.pool).await?;
    tags.retain(|(tag, _)| analyzer::is_valid_tag(tag));
    let text: String = tags
        .iter()
        .map(|(tag, count)| format!("{count} {tag}\n"))
        .collect();
    let json = json!({
        "tags": tags.iter().map(|(tag, count)| json!({"tag": tag, "count": count})).collect::<Vec<_>>(),
    });
    Ok(format.reply(StatusCode::OK, text, json))
}
