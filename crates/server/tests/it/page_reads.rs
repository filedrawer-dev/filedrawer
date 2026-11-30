//! Seams: the router, for which fetches of the home page and the install path's pages
//! count (design.md, Agent interface), and `page_reads::record` and
//! `page_reads::tidy` with a chosen time, for how days close and the cap drops reads.

use crate::common;

use axum::body::Body;
use axum::http::Request;
use common::{TestApp, browser_account, owner, test_app};
use filedrawer_server::page_reads::{self, Kind, PAGES, PageCounter};
use time::macros::datetime;

const BROWSER: &str = "Mozilla/5.0 Firefox/140.0";

/// A browser opening `path` from `ip`, with `cookie` if given.
fn browser_get(path: &str, ip: &str, cookie: Option<&str>) -> Request<Body> {
    let mut request = Request::get(path)
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-mode", "navigate")
        .header("user-agent", BROWSER)
        .header("x-forwarded-for", ip);
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    request.body(Body::empty()).unwrap()
}

/// A fetch of `path` by `user_agent` from `ip`, as curl or an agent's fetch tool sends.
fn tool_get(path: &str, ip: &str, user_agent: &str) -> Request<Body> {
    Request::get(path)
        .header("user-agent", user_agent)
        .header("x-forwarded-for", ip)
        .body(Body::empty())
        .unwrap()
}

/// Sends `request` over a connection from Caddy on the same host, which forwards the
/// client's address, and waits for its count to be written.
async fn send(app: &TestApp, request: Request<Body>) {
    let reply = app.send_from("127.0.0.1:40000", request).await;
    assert!(reply.status.is_success(), "{}", reply.body);
    app.state.page_reads.settled().await;
}

/// Today's readers as (page, kind, readers), in order.
async fn readers(app: &TestApp) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT path, kind, COUNT(*) FROM page_readers GROUP BY path, kind ORDER BY path, kind",
    )
    .fetch_all(&app.pool)
    .await
    .unwrap()
}

fn row(page: &str, kind: &str, readers: i64) -> (String, String, i64) {
    (page.to_string(), kind.to_string(), readers)
}

#[tokio::test]
async fn each_counted_page_counts_a_reader_once_a_day_and_apart_by_kind() {
    let app = test_app().await;
    for page in PAGES {
        for _ in 0..2 {
            send(&app, tool_get(page, "203.0.113.1", "curl/8.5.0")).await;
            send(&app, browser_get(page, "203.0.113.1", None)).await;
        }
    }
    let mut expected: Vec<_> = PAGES
        .iter()
        .flat_map(|page| [row(page, "other", 1), row(page, "page", 1)])
        .collect();
    expected.sort();
    assert_eq!(readers(&app).await, expected);
}

#[tokio::test]
async fn readers_count_apart_by_ip_and_by_user_agent() {
    let app = test_app().await;
    send(&app, tool_get("/skill.md", "203.0.113.1", "curl/8.5.0")).await;
    send(
        &app,
        tool_get("/skill.md", "203.0.113.1", "Claude-User/1.0"),
    )
    .await;
    send(&app, tool_get("/skill.md", "203.0.113.2", "curl/8.5.0")).await;
    assert_eq!(readers(&app).await, [row("/skill.md", "other", 3)]);
}

#[tokio::test]
async fn every_view_of_the_home_page_counts_as_the_home_page() {
    let app = test_app().await;
    send(&app, browser_get("/?view=read", "203.0.113.1", None)).await;
    send(
        &app,
        browser_get("/?view=recent&page=2", "203.0.113.2", None),
    )
    .await;
    assert_eq!(readers(&app).await, [row("/", "page", 2)]);
}

#[tokio::test]
async fn a_head_a_prefetch_and_other_paths_dont_count() {
    let app = test_app().await;
    send(
        &app,
        Request::head("/install.sh")
            .header("x-forwarded-for", "203.0.113.1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let mut prefetch = browser_get("/", "203.0.113.2", None);
    prefetch
        .headers_mut()
        .insert("sec-purpose", "prefetch;prerender".parse().unwrap());
    send(&app, prefetch).await;
    for path in [
        "/terms",
        "/entry-format.md",
        "/skills/filedrawer-submit/references/upgrade.sh",
    ] {
        send(&app, tool_get(path, "203.0.113.3", "curl/8.5.0")).await;
    }
    assert_eq!(readers(&app).await, []);
}

#[tokio::test]
async fn an_admin_and_a_suspended_account_dont_count_but_a_member_does() {
    let app = test_app().await;
    let owner_cookie = owner(&app).await;
    send(&app, browser_get("/", "203.0.113.1", Some(&owner_cookie))).await;
    let (cookie, _) = browser_account(&app, "mallory@example.com").await;
    let account = common::account_id(&app, &cookie).await;
    app.form(
        &format!("/admin/accounts/{account}/suspend"),
        &[],
        Some(&owner_cookie),
    )
    .await;
    send(&app, browser_get("/", "203.0.113.2", Some(&cookie))).await;
    assert_eq!(readers(&app).await, []);
    let (member, _) = browser_account(&app, "alice@example.com").await;
    // One account on two addresses is one reader.
    send(&app, browser_get("/", "203.0.113.3", Some(&member))).await;
    send(&app, browser_get("/", "203.0.113.4", Some(&member))).await;
    assert_eq!(readers(&app).await, [row("/", "page", 1)]);
}

async fn daily(app: &TestApp) -> Vec<(String, String, String, i64)> {
    sqlx::query_as("SELECT path, day, kind, readers FROM page_reads_daily ORDER BY path, day, kind")
        .fetch_all(&app.pool)
        .await
        .unwrap()
}

async fn dropped(app: &TestApp) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT path, day, dropped FROM page_reads_dropped ORDER BY path, day")
        .fetch_all(&app.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_day_closes_after_ten_past_midnight_into_counts_and_keeps_no_reader() {
    let app = test_app().await;
    let counter = PageCounter::default();
    let at = datetime!(2026-11-19 12:00 UTC);
    for (kind, reader) in [(Kind::Other, "a"), (Kind::Other, "b"), (Kind::Page, "a")] {
        page_reads::record(&app.pool, &counter, "/skill.md", kind, reader, at)
            .await
            .unwrap();
    }
    page_reads::tidy(&app.pool, &counter, datetime!(2026-11-20 00:05 UTC))
        .await
        .unwrap();
    assert_eq!(daily(&app).await, []);
    // A read just before midnight that lands late still counts for its day.
    page_reads::record(
        &app.pool,
        &counter,
        "/skill.md",
        Kind::Other,
        "c",
        datetime!(2026-11-19 23:59:59 UTC),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        page_reads::tidy(&app.pool, &counter, datetime!(2026-11-20 00:11 UTC))
            .await
            .unwrap();
    }
    let day = |kind: &str, readers| {
        (
            "/skill.md".to_string(),
            "2026-11-19".to_string(),
            kind.to_string(),
            readers,
        )
    };
    assert_eq!(daily(&app).await, [day("other", 3), day("page", 1)]);
    assert_eq!(readers(&app).await, []);
}

#[tokio::test]
async fn past_a_pages_cap_reads_are_dropped_while_other_pages_still_count() {
    let app = test_app().await;
    let counter = PageCounter::new(2);
    let at = datetime!(2026-11-19 12:00 UTC);
    // "a" counted before the cap is still known; "c" past it drops on every read.
    for reader in ["a", "b", "c", "c", "a"] {
        page_reads::record(&app.pool, &counter, "/", Kind::Other, reader, at)
            .await
            .unwrap();
    }
    page_reads::record(&app.pool, &counter, "/install.sh", Kind::Other, "c", at)
        .await
        .unwrap();
    assert_eq!(
        readers(&app).await,
        [row("/", "other", 2), row("/install.sh", "other", 1)]
    );
    // The tidier writes the drops of the day so far, and adds later ones to them.
    page_reads::tidy(&app.pool, &counter, datetime!(2026-11-19 13:00 UTC))
        .await
        .unwrap();
    page_reads::record(&app.pool, &counter, "/", Kind::Page, "d", at)
        .await
        .unwrap();
    page_reads::tidy(&app.pool, &counter, datetime!(2026-11-20 01:00 UTC))
        .await
        .unwrap();
    assert_eq!(
        dropped(&app).await,
        [("/".to_string(), "2026-11-19".to_string(), 3)]
    );
}

#[tokio::test]
async fn drops_not_yet_written_when_a_day_ends_are_kept_for_their_day() {
    let app = test_app().await;
    let counter = PageCounter::new(1);
    for reader in ["a", "b", "c"] {
        page_reads::record(
            &app.pool,
            &counter,
            "/",
            Kind::Other,
            reader,
            datetime!(2026-11-19 23:50 UTC),
        )
        .await
        .unwrap();
    }
    page_reads::record(
        &app.pool,
        &counter,
        "/",
        Kind::Other,
        "a",
        datetime!(2026-11-20 00:01 UTC),
    )
    .await
    .unwrap();
    page_reads::tidy(&app.pool, &counter, datetime!(2026-11-20 01:00 UTC))
        .await
        .unwrap();
    assert_eq!(
        dropped(&app).await,
        [("/".to_string(), "2026-11-19".to_string(), 2)]
    );
}

#[tokio::test]
async fn a_new_day_takes_readers_again() {
    let app = test_app().await;
    let counter = PageCounter::new(1);
    for at in [
        datetime!(2026-11-19 12:00 UTC),
        datetime!(2026-11-20 12:00 UTC),
    ] {
        page_reads::record(&app.pool, &counter, "/", Kind::Other, "a", at)
            .await
            .unwrap();
    }
    let days: Vec<String> = sqlx::query_scalar("SELECT day FROM page_readers ORDER BY day")
        .fetch_all(&app.pool)
        .await
        .unwrap();
    assert_eq!(days, ["2026-11-19", "2026-11-20"]);
}
