//! The page counter (design.md, Agent interface): how many different readers fetched
//! the home page and the pages an agent reads on its way to the skills, each UTC day,
//! so the owner can read the funnel through SQL: `/`, then `/skill.md`, then
//! `/install.sh` (the installer downloaded), or a skill's `SKILL.md` (a skill used
//! without installing it).
//!
//! Unlike the read counter (`reads`), every client counts, kept apart as a browser's
//! (`page`) or anything else's (`other`): agents fetch these with their own fetch
//! tools and curl, not the skills. A reader is hashed with a salt that lives only in
//! memory, as there; the hourly tidier keeps only counts once a day ends.
//!
//! Each page counts at most `DAILY_CAP` readers a day. Past it, the server remembers
//! no more readers of that page and writes nothing: it counts the reads in memory,
//! and the tidier adds them to the day's dropped count. So a client rotating its
//! User-Agent grows neither the database nor memory past the cap.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::{HeaderMap, Method};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use time::{Date, Duration, OffsetDateTime};
use tokio::sync::Notify;

use crate::AppState;
use crate::db;
use crate::limits::ClientIp;
use crate::reads;
use crate::respond::wants_page;
use crate::routes::account::optional_session_account;

/// The pages counted: the home page, the install instructions, the installer, and
/// each skill's `SKILL.md`, which install.md has an agent read when it won't install.
pub const PAGES: [&str; 5] = [
    "/",
    "/skill.md",
    "/install.sh",
    "/skills/filedrawer-search/SKILL.md",
    "/skills/filedrawer-submit/SKILL.md",
];

/// The most readers counted for one page in one UTC day, across kinds.
pub const DAILY_CAP: usize = 10_000;

/// How many days the dropped counts are kept, as long as the read counter's totals.
const DAYS_KEPT: i64 = 90;

/// How long after midnight UTC a day stays open, for a read that began just before.
const GRACE: Duration = Duration::minutes(10);

/// What a counted GET is: a page a browser opened, or any other client's fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Page,
    Other,
}

impl Kind {
    /// The kind of a GET with `headers`, or `None` for a browser's prefetch or
    /// prerender, which no one asked to read.
    pub fn of(headers: &HeaderMap) -> Option<Kind> {
        if reads::is_prefetch(headers) {
            return None;
        }
        Some(match wants_page(headers) {
            true => Kind::Page,
            false => Kind::Other,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Page => "page",
            Kind::Other => "other",
        }
    }
}

/// The most counts being written at once. Past it, a read counts as dropped, so a
/// flood with a slow database can't queue tasks without bound.
const MAX_IN_FLIGHT: usize = 256;

/// Today's salt and each page's readers counted today, the reads past a page's cap
/// not yet written, in memory only; and the counts still being written.
#[derive(Debug)]
pub struct PageCounter {
    cap: usize,
    counted: Mutex<Counted>,
    pending: AtomicUsize,
    settled: Notify,
}

#[derive(Debug, Default)]
struct Counted {
    today: Option<Today>,
    /// The reads past a page's cap, by day and page, until the tidier writes them; a
    /// day's stay after it ends.
    dropped: HashMap<(Date, &'static str), i64>,
}

#[derive(Debug)]
struct Today {
    day: Date,
    salt: [u8; 32],
    seen: HashMap<&'static str, HashSet<[u8; 32]>>,
}

/// What a read is to the counter.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// A reader not counted today: its hash.
    First([u8; 32]),
    /// A reader already counted today, or a read past the page's cap, counted only
    /// as dropped.
    Uncounted,
}

impl PageCounter {
    /// A counter that takes at most `cap` readers of each page a day.
    pub fn new(cap: usize) -> PageCounter {
        PageCounter {
            cap,
            counted: Mutex::new(Counted::default()),
            pending: AtomicUsize::new(0),
            settled: Notify::new(),
        }
    }

    /// The most readers it takes of each page a day.
    pub fn cap(&self) -> i64 {
        self.cap as i64
    }

    /// Waits until every count started so far is written.
    pub async fn settled(&self) {
        loop {
            let notified = self.settled.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn counted(&self) -> MutexGuard<'_, Counted> {
        self.counted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What a read of `page` by `reader` as `kind` on `day` is. A page's set stops
    /// growing at the cap, so a read past it is remembered only as a count.
    fn read(&self, day: Date, page: &'static str, kind: Kind, reader: &str) -> Read {
        let mut counted = self.counted();
        let Counted { today, dropped } = &mut *counted;
        if today.as_ref().is_none_or(|today| today.day != day) {
            let mut salt = [0u8; 32];
            rand::fill(&mut salt[..]);
            *today = Some(Today {
                day,
                salt,
                seen: HashMap::new(),
            });
        }
        let today = today.as_mut().expect("set above");
        let mut hash = Sha256::new();
        hash.update(today.salt);
        hash.update(page.as_bytes());
        hash.update([0]);
        hash.update(kind.name().as_bytes());
        hash.update([0]);
        hash.update(reader.as_bytes());
        let hash: [u8; 32] = hash.finalize().into();
        let seen = today.seen.entry(page).or_default();
        if seen.contains(&hash) {
            Read::Uncounted
        } else if seen.len() >= self.cap {
            *dropped.entry((day, page)).or_default() += 1;
            Read::Uncounted
        } else {
            seen.insert(hash);
            Read::First(hash)
        }
    }

    /// Counts a read of `page` on `day` as dropped without looking at its reader.
    fn drop_read(&self, day: Date, page: &'static str) {
        *self.counted().dropped.entry((day, page)).or_default() += 1;
    }

    /// The reads past each page's cap not yet written, by day and page.
    fn take_dropped(&self) -> Vec<((Date, &'static str), i64)> {
        self.counted().dropped.drain().collect()
    }

    /// Puts back drops `take_dropped` took that weren't written.
    fn restore_dropped(&self, dropped: &[((Date, &'static str), i64)]) {
        let mut counted = self.counted();
        for (key, count) in dropped {
            *counted.dropped.entry(*key).or_default() += count;
        }
    }

    /// The reads of `page` on `day` past its cap that the tidier hasn't written yet.
    pub fn unwritten_dropped(&self, day: Date, page: &'static str) -> i64 {
        self.counted()
            .dropped
            .get(&(day, page))
            .copied()
            .unwrap_or(0)
    }
}

impl Default for PageCounter {
    fn default() -> PageCounter {
        PageCounter::new(DAILY_CAP)
    }
}

/// A count being written, marked done when dropped, so one that panics can't leave
/// `settled` waiting.
struct Pending(Arc<PageCounter>);

impl Pending {
    /// Marks a count started, and the number started before it and not yet done.
    fn start(counter: &Arc<PageCounter>) -> (Pending, usize) {
        let before = counter.pending.fetch_add(1, Ordering::AcqRel);
        (Pending(counter.clone()), before)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.settled.notify_waiters();
        }
    }
}

/// Counts a request for `page`, if it is a GET that counts, off the request's path: the
/// page is served without waiting for the database. A failure is logged.
pub fn count(
    state: &AppState,
    page: &'static str,
    method: &Method,
    headers: &HeaderMap,
    ip: &ClientIp,
) {
    if method != Method::GET {
        return;
    }
    let Some(kind) = Kind::of(headers) else {
        return;
    };
    let (pending, in_flight) = Pending::start(&state.page_reads);
    if in_flight >= MAX_IN_FLIGHT {
        state
            .page_reads
            .drop_read(OffsetDateTime::now_utc().date(), page);
        return;
    }
    let state = state.clone();
    let headers = headers.clone();
    let ip = ip.clone();
    tokio::spawn(async move {
        let _pending = pending;
        let counted = async {
            let account = match kind {
                Kind::Page => optional_session_account(&headers, &state).await?,
                Kind::Other => None,
            };
            if let Some(account) = &account
                && !reads::counts_as_reader(&state.pool, account).await?
            {
                return Ok(());
            }
            let reader = reads::reader(account.as_deref(), &ip, &headers);
            record(
                &state.pool,
                &state.page_reads,
                page,
                kind,
                &reader,
                OffsetDateTime::now_utc(),
            )
            .await
        };
        if let Err(error) = counted.await {
            tracing::error!(%error, page, "counting a page's reader failed");
        }
    });
}

/// Counts one read of `page` by `reader` at `now`, unless it was counted today already
/// or is past the page's cap.
pub async fn record(
    pool: &SqlitePool,
    counter: &PageCounter,
    page: &'static str,
    kind: Kind,
    reader: &str,
    now: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    let day = now.date();
    let Read::First(hash) = counter.read(day, page, kind, reader) else {
        return Ok(());
    };
    let (day, kind, hash) = (day.to_string(), kind.name(), hash.to_vec());
    sqlx::query!(
        "INSERT OR IGNORE INTO page_readers (path, day, kind, reader) VALUES (?, ?, ?, ?)",
        page,
        day,
        kind,
        hash
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Writes the reads dropped past each page's cap, then closes each day that ended
/// more than ten minutes before `now`: adds its readers into each page's daily counts
/// and deletes its rows. Each step is one transaction.
pub async fn tidy(
    pool: &SqlitePool,
    counter: &PageCounter,
    now: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    let dropped = counter.take_dropped();
    if !dropped.is_empty()
        && let Err(error) = write_dropped(pool, &dropped).await
    {
        counter.restore_dropped(&dropped);
        return Err(error);
    }
    let open = (now - GRACE).date().to_string();
    let days = sqlx::query_scalar!(
        "SELECT DISTINCT day FROM page_readers WHERE day < ? ORDER BY day",
        open
    )
    .fetch_all(pool)
    .await?;
    for day in days {
        let mut tx = db::write_tx(pool).await?;
        sqlx::query!(
            "INSERT INTO page_reads_daily (path, day, kind, readers)
             SELECT path, day, kind, COUNT(*) FROM page_readers WHERE day = ?1
             GROUP BY path, kind
             ON CONFLICT (path, day, kind) DO UPDATE SET readers = readers + excluded.readers",
            day
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query!("DELETE FROM page_readers WHERE day = ?", day)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    let before = (now.date() - Duration::days(DAYS_KEPT)).to_string();
    sqlx::query!("DELETE FROM page_reads_dropped WHERE day < ?", before)
        .execute(pool)
        .await?;
    Ok(())
}

/// Adds `dropped` to each day's and page's dropped count, in one transaction.
async fn write_dropped(
    pool: &SqlitePool,
    dropped: &[((Date, &'static str), i64)],
) -> Result<(), sqlx::Error> {
    let mut tx = db::write_tx(pool).await?;
    for ((day, page), count) in dropped {
        let day = day.to_string();
        sqlx::query!(
            "INSERT INTO page_reads_dropped (path, day, dropped) VALUES (?, ?, ?)
             ON CONFLICT (path, day) DO UPDATE SET dropped = dropped + excluded.dropped",
            page,
            day,
            count
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}
