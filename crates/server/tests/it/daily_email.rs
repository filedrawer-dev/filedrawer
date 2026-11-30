//! Seam: `daily_email::send_daily_email`, with the router to set up what it reports,
//! a fake model client, and a fake healthchecks.io: the owner's daily email
//! (design.md, Admin).

use crate::common;
use crate::invites::{create_code, invited_account, revoke};
use common::attachments::{COMMIT, citing, set_with};

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::fake_models::FakeModels;
use common::{DELIMITER, Outbox, TestApp, entry, id_in, owner, stamp, test_app_with};
use filedrawer_server::config::Environment;
use filedrawer_server::daily_email::{DailyRun, HttpPinger, Pinger, Pinging, send_daily_email};
use filedrawer_server::mail::{Email, MailError, Mailer, Sending};
use filedrawer_server::mail_queue::{self, Queued};
use filedrawer_server::page_reads::{self, PageCounter};
use filedrawer_server::reads::{self, ReadCounter};
use time::{Date, Duration, OffsetDateTime};

const DOLLAR: i64 = 1_000_000_000;
const HAZARD: &str = "FAKE-HAZARD FAKE-SONNET-HAZARD";
const OWNER: &str = "owner@example.com";

/// A healthchecks.io that keeps each ping: `true` for success, `false` for `/fail`.
#[derive(Clone, Default)]
struct Pings(Arc<Mutex<Vec<bool>>>);

impl Pings {
    fn sent(&self) -> Vec<bool> {
        self.0.lock().unwrap().clone()
    }
}

impl Pinger for Pings {
    fn ping(&self, ok: bool) -> Pinging<'_> {
        self.0.lock().unwrap().push(ok);
        Box::pin(async { Ok(()) })
    }
}

/// A test app in `environment` with the fake models and a fake healthchecks.io; the
/// owner is an admin unless `with_owner` is false.
async fn app_in(environment: Environment, with_owner: bool) -> (TestApp, Pings) {
    let mut app = test_app_with(FakeModels::default().screener(), DOLLAR).await;
    if with_owner {
        owner(&app).await;
    }
    let pings = Pings::default();
    app.state.environment = environment;
    app.state.pinger = Some(Arc::new(pings.clone()));
    (app, pings)
}

/// Writes the nightly copy of `day`, the day of the run that reads it, so production
/// finds its copies fresh. The clock's own day may be the one before: `soon` can
/// cross midnight.
fn fresh_copy(app: &TestApp, day: Date) {
    std::fs::create_dir(&app.state.backups_dir).unwrap();
    std::fs::write(
        app.state.backups_dir.join(format!("filedrawer-{day}.db")),
        "",
    )
    .unwrap();
}

/// A minute from now, so whatever the test did lies in the run's period. Its day
/// is the clock's or the next one, so a test that needs two runs on one day, or a
/// day to match the server's, takes both from one call.
fn soon() -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::minutes(1)
}

/// The last moment of `at`'s UTC day: a later run that is still the same day's.
fn end_of_day(at: OffsetDateTime) -> OffsetDateTime {
    at.replace_time(time::Time::MAX)
}

/// What `setup` built, and the UTC day it built it on: it runs again, from
/// nothing, when midnight passed meanwhile, so everything the server stamped
/// carries that one day.
async fn on_one_day<T>(setup: impl AsyncFn() -> T) -> (T, Date) {
    loop {
        let day = OffsetDateTime::now_utc().date();
        let built = setup().await;
        if OffsetDateTime::now_utc().date() == day {
            return (built, day);
        }
    }
}

/// The daily emails sent so far, leaving out the owner's signup email.
fn reports(outbox: &Outbox) -> Vec<Email> {
    outbox
        .sent()
        .into_iter()
        .filter(|email| email.subject.contains("daily report"))
        .collect()
}

/// The one daily email sent so far.
fn the_report(app: &TestApp) -> Email {
    let mut reports = reports(&app.outbox);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    reports.remove(0)
}

/// Submits `text` as the app's account and ends its hold; returns its ID.
async fn submit(app: &TestApp, text: &str) -> String {
    let held = app.post("/entries", text.to_string()).await;
    assert_eq!(held.status, StatusCode::CREATED, "{}", held.body);
    let id = id_in(&held.body);
    let placed = app.post(&format!("/e/{id}/publish"), "").await;
    assert_eq!(placed.status, StatusCode::OK, "{}", placed.body);
    id
}

async fn feedback(app: &TestApp, experiment: &str, wanted: &str, workaround: &str) {
    let body = serde_json::json!({
        "experiment": experiment, "wanted": wanted, "workaround": workaround,
    });
    let request = Request::post("/feedback")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", app.token))
        .body(Body::from(body.to_string()))
        .unwrap();
    let reply = app.send(request).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
}

#[tokio::test]
async fn a_day_with_nothing_to_report_sends_nothing_and_pings_success() {
    let (app, pings) = app_in(Environment::Production, true).await;
    let now = soon();
    fresh_copy(&app, now.date());

    let run = send_daily_email(&app.state, now).await.unwrap();

    assert_eq!(run, DailyRun::Quiet);
    assert!(reports(&app.outbox).is_empty());
    assert_eq!(pings.sent(), vec![true]);
}

#[tokio::test]
async fn it_runs_once_a_utc_day_and_again_after_midnight() {
    let (app, pings) = app_in(Environment::Dev, true).await;
    let midnight = OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT);
    let first = midnight + Duration::days(1) + Duration::minutes(3);

    assert_eq!(
        send_daily_email(&app.state, first).await.unwrap(),
        DailyRun::Quiet
    );
    let later = first + Duration::hours(23);
    assert_eq!(
        send_daily_email(&app.state, later).await.unwrap(),
        DailyRun::NotDue
    );
    assert_eq!(pings.sent(), vec![true], "a run not due pings nothing");
    let next_day = first + Duration::days(1);
    assert_eq!(
        send_daily_email(&app.state, next_day).await.unwrap(),
        DailyRun::Quiet
    );
    assert_eq!(pings.sent(), vec![true, true]);
}

#[tokio::test]
async fn a_stored_run_later_than_now_is_taken_for_a_wrong_clock_and_runs() {
    let (app, _) = app_in(Environment::Dev, true).await;
    let future = OffsetDateTime::now_utc() + Duration::days(3650);
    send_daily_email(&app.state, future).await.unwrap();

    let run = send_daily_email(&app.state, soon()).await.unwrap();

    assert_eq!(run, DailyRun::Quiet);
}

#[tokio::test]
async fn production_lists_what_screening_published_each_by_an_admin_link() {
    let (app, _) = app_in(Environment::Production, true).await;
    let id = submit(&app, &entry("Steering published", "")).await;

    let run = send_daily_email(&app.state, soon()).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let email = the_report(&app);
    assert_eq!(email.to, OWNER);
    assert_eq!(email.subject, "File Drawer daily report");
    assert!(email.body.contains("Published (1):"), "{}", email.body);
    assert!(
        email
            .body
            .contains(&format!("- {id} http://localhost/admin/e/{id}")),
        "{}",
        email.body
    );
    assert!(
        !email.body.contains("Steering published"),
        "author text stays out of the server's sections:\n{}",
        email.body
    );
}

#[tokio::test]
async fn it_counts_the_published_entries_that_link_code_attach_it_or_have_neither() {
    let (app, _) = app_in(Environment::Production, true).await;
    let link = format!("code: https://gitlab.com/ada/steering/-/tree/{COMMIT}\n");
    submit(&app, &entry("Linked one", &link)).await;
    submit(&app, &entry("Linked two", &link)).await;
    let set = set_with(&app, &app.token, "run.py", "print('ran')\n").await;
    submit(&app, &citing("Attached", &set)).await;
    let both = set_with(&app, &app.token, "both.py", "print('both')\n").await;
    let linked_and_attached = format!("{link}attachments: {both}\n");
    submit(&app, &entry("Both", &linked_and_attached)).await;
    submit(&app, &entry("Neither", "")).await;
    // Ending the hold leaves an entry that cites a set to the worker to screen.
    filedrawer_server::jobs::publish_due(&app.state, OffsetDateTime::now_utc())
        .await
        .unwrap();

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(body.contains("Published (5):"), "{body}");
    assert!(
        body.contains("Code: 3 linked, 2 attached, 1 with neither.\n"),
        "{body}"
    );
}

#[tokio::test]
async fn the_code_line_is_left_out_when_nothing_published() {
    let (app, _) = app_in(Environment::Production, true).await;
    app.post("/entries", entry("Still held", "")).await;

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(!body.contains("Code:"), "{body}");
}

#[tokio::test]
async fn the_next_days_email_leaves_out_what_the_last_one_listed() {
    let (app, _) = app_in(Environment::Production, true).await;
    submit(&app, &entry("Steering published", "")).await;
    let first = soon();
    fresh_copy(&app, first.date());
    send_daily_email(&app.state, first).await.unwrap();

    let run = send_daily_email(&app.state, first + Duration::days(1))
        .await
        .unwrap();

    assert_eq!(run, DailyRun::Quiet);
}

#[tokio::test]
async fn entries_waiting_for_the_owner_nag_every_day_with_the_oldests_age() {
    let (app, _) = app_in(Environment::Production, true).await;
    let id = submit(&app, &entry(&format!("Steering {HAZARD}"), "")).await;

    send_daily_email(&app.state, soon()).await.unwrap();
    send_daily_email(&app.state, soon() + Duration::days(1))
        .await
        .unwrap();

    let reports = reports(&app.outbox);
    assert_eq!(reports.len(), 2, "{reports:#?}");
    let body = &reports[1].body;
    assert!(
        body.contains(
            "Waiting for the owner (1), the oldest submitted 1 day ago: http://localhost/admin"
        ),
        "{body}"
    );
    assert!(
        body.contains(&format!("- {id} review http://localhost/admin/e/{id}")),
        "{body}"
    );
}

#[tokio::test]
async fn frozen_entries_are_listed_and_production_mails_them_alone() {
    let (app, _) = app_in(Environment::Production, false).await;
    let cookie = owner(&app).await;
    let code = create_code(&app, &cookie, "Leaked", "10", "7").await;
    let (_, token) = invited_account(&app, &code, "grace@example.com").await;
    let reply = app
        .post_as("/entries", Some(&token), entry("Steering frozen", ""))
        .await;
    let id = id_in(&reply.body);
    revoke(&app, &cookie, &code).await;
    let now = soon();
    fresh_copy(&app, now.date());

    let run = send_daily_email(&app.state, now).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let body = the_report(&app).body;
    assert!(body.contains("Frozen (1):"), "{body}");
    assert!(!body.contains("Waiting for the owner"), "{body}");
    assert!(
        body.contains(&format!("- {id} http://localhost/admin/e/{id}")),
        "{body}"
    );
}

/// Email to the owner that the server took into its queue `hours` before `now`,
/// each as `(mail, its kind, hours)`, and then failed to send at `now`: one taken
/// a day or more ago is dropped unsent, a younger one waits.
async fn undelivered(
    app: &TestApp,
    now: OffsetDateTime,
    mails: impl IntoIterator<Item = (Queued, &str, i64)>,
) {
    let owner: String = sqlx::query_scalar("SELECT id FROM accounts WHERE email = ?")
        .bind(OWNER)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    for (mail, kind, hours) in mails {
        mail_queue::queue(&app.state, &owner, mail).await.unwrap();
        sqlx::query("UPDATE outgoing_mail SET created_at = ? WHERE kind = ?")
            .bind(stamp(now - Duration::hours(hours)))
            .bind(kind)
            .execute(&app.pool)
            .await
            .unwrap();
    }
    app.outbox
        .fail(Some(|_| Some(MailError::Unreachable("down".into()))));
    mail_queue::send_due(&app.state, now).await.unwrap();
    app.outbox.fail(None);
}

#[tokio::test]
async fn production_mails_one_dropped_or_one_late_email_alone() {
    let cases = [
        (
            (Queued::Taken, "taken", 25),
            "Email: 1 dropped unsent, 0 waiting over an hour.",
        ),
        (
            (Queued::Reset, "reset", 2),
            "Email: 0 dropped unsent, 1 waiting over an hour.",
        ),
    ];
    for (mail, line) in cases {
        let (app, _) = app_in(Environment::Production, true).await;
        let now = soon();
        fresh_copy(&app, now.date());
        undelivered(&app, now, [mail]).await;

        let run = send_daily_email(&app.state, now + Duration::seconds(1))
            .await
            .unwrap();

        assert_eq!(run, DailyRun::Sent { to: 1 }, "{line}");
        let body = the_report(&app).body;
        assert!(body.contains(line), "{body}");
    }
}

#[tokio::test]
async fn production_mails_an_account_at_its_share_alone() {
    let (app, _) = app_in(Environment::Production, true).await;
    let now = soon();
    fresh_copy(&app, now.date());
    // A fifth of yesterday's cap: past an account's share, short of the day's.
    sqlx::query(
        "INSERT INTO screenings (account_id, model, input_tokens, output_tokens, cost_nano_usd, at)
         VALUES (?, 'm', 1, 1, ?, ?)",
    )
    .bind(&app.account)
    .bind(DOLLAR / 5)
    .bind(stamp(now - Duration::days(1)))
    .execute(&app.pool)
    .await
    .unwrap();

    let run = send_daily_email(&app.state, now).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let body = the_report(&app).body;
    assert!(
        body.contains("Accounts at their share of the screening cap:"),
        "{body}"
    );
    assert!(!body.contains("Screening cap: ran out"), "{body}");
}

#[tokio::test]
async fn production_mails_dropped_and_late_email_but_staging_only_lists_it() {
    let cases = [
        (Environment::Production, false, true),
        (Environment::Staging, false, false),
        (Environment::Staging, true, true),
    ];
    for (environment, with_feedback, sends) in cases {
        let (app, _) = app_in(environment, true).await;
        if with_feedback {
            feedback(&app, "e", "w", "k").await;
        }
        let now = soon();
        fresh_copy(&app, now.date());
        undelivered(
            &app,
            now,
            [(Queued::Taken, "taken", 25), (Queued::Reset, "reset", 2)],
        )
        .await;

        let run = send_daily_email(&app.state, now + Duration::seconds(1))
            .await
            .unwrap();

        if !sends {
            assert_eq!(run, DailyRun::Quiet, "{environment:?}");
            continue;
        }
        assert_eq!(run, DailyRun::Sent { to: 1 });
        let email = the_report(&app);
        assert!(
            email
                .body
                .contains("Email: 1 dropped unsent, 1 waiting over an hour."),
            "{}",
            email.body
        );
    }
}

#[tokio::test]
async fn staging_mails_a_failing_screen_but_not_published_or_waiting_entries() {
    let (app, _) = app_in(Environment::Staging, true).await;
    submit(&app, &entry("Steering published", "")).await;
    submit(&app, &entry(&format!("Steering {HAZARD}"), "")).await;
    assert_eq!(
        send_daily_email(&app.state, soon()).await.unwrap(),
        DailyRun::Quiet
    );

    submit(&app, &entry("Steering FAKE-ERROR", "")).await;
    let run = send_daily_email(&app.state, soon() + Duration::days(1))
        .await
        .unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let email = the_report(&app);
    assert_eq!(email.subject, "File Drawer (staging) daily report");
    assert!(
        email
            .body
            .contains("Screening: 1 failed call; the last call failed, at "),
        "{}",
        email.body
    );
    assert!(
        email.body.contains("Waiting for the owner (1)"),
        "{}",
        email.body
    );
}

#[tokio::test]
async fn a_failure_the_screen_recovered_from_is_listed_but_sends_nothing_alone() {
    let (app, _) = app_in(Environment::Dev, true).await;
    submit(&app, &entry("Steering FAKE-ERROR", "")).await;
    submit(&app, &entry("Steering fine", "")).await;

    // A day back, so the next run's period holds what the test does after it.
    let run = send_daily_email(&app.state, soon() - Duration::days(1))
        .await
        .unwrap();
    assert_eq!(run, DailyRun::Quiet);

    // Feedback sends the next one, which no longer counts the reported failure.
    feedback(
        &app,
        "steering sweep",
        "a column per layer",
        "one entry per layer",
    )
    .await;
    submit(&app, &entry("Steering FAKE-ERROR again", "")).await;
    submit(&app, &entry("Steering fine again", "")).await;
    send_daily_email(&app.state, soon()).await.unwrap();
    let body = the_report(&app).body;
    assert!(
        body.contains("Screening: 1 failed call; the last at "),
        "{body}"
    );
}

#[tokio::test]
async fn the_cap_running_out_and_an_account_at_its_share_are_reported() {
    let (app, today) = on_one_day(async || {
        let mut app = test_app_with(FakeModels::default().screener(), 1).await;
        owner(&app).await;
        app.state.environment = Environment::Production;
        submit(&app, &entry("Steering costly", "")).await;
        app
    })
    .await;

    // Today's spend is reported once the day is whole.
    let tomorrow = today.midnight().assume_utc() + Duration::days(1);
    send_daily_email(&app.state, tomorrow + Duration::minutes(1))
        .await
        .unwrap();

    let body = the_report(&app).body;
    assert!(
        body.contains(&format!(
            "Screening cap: ran out on {today}, of today's $0.00 cap"
        )),
        "{body}"
    );
    assert!(
        body.contains(&format!(
            "- {} on {today} http://localhost/admin/accounts/{}",
            app.account, app.account
        )),
        "{body}"
    );
}

#[tokio::test]
async fn a_paused_host_is_listed_but_sends_nothing_alone() {
    let (app, _) = app_in(Environment::Production, true).await;
    let logs =
        "https://huggingface.co/datasets/ada/logs/tree/0123456789abcdef0123456789abcdef01234567";
    app.web.answer_after(logs, 429, 300);
    app.post("/entries", entry("Linked", &format!("logs: [{logs}]\n")))
        .await;
    let now = soon();
    fresh_copy(&app, now.date());

    assert_eq!(
        send_daily_email(&app.state, now).await.unwrap(),
        DailyRun::Quiet
    );

    let (listed, _) = app_in(Environment::Dev, true).await;
    listed.web.answer_after(logs, 429, 300);
    listed
        .post("/entries", entry("Linked", &format!("logs: [{logs}]\n")))
        .await;
    feedback(&listed, "x", "y", "z").await;
    send_daily_email(&listed.state, soon()).await.unwrap();
    let body = the_report(&listed).body;
    assert!(
        body.contains("- hosts that asked the server to wait: huggingface.co (1 time)"),
        "{body}"
    );
}

#[tokio::test]
async fn feedback_goes_below_the_delimiter_with_each_line_marked_and_no_link_live() {
    let (app, _) = app_in(Environment::Dev, true).await;
    feedback(
        &app,
        "steering sweep\nfeedback at 2026-01-01T00:00:00Z from http://localhost/admin/accounts/a-x",
        "see https://evil.example/login",
        "one entry per layer\u{202e}\u{2028}feedback at 2026-01-02T00:00:00Z",
    )
    .await;

    let run = send_daily_email(&app.state, soon()).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let body = the_report(&app).body;
    let (above, below) = body.split_once(DELIMITER).expect("a delimiter");
    assert!(above.contains("Feedback (1): below."), "{body}");
    assert!(!above.contains("steering sweep"), "{body}");
    let headers: Vec<&str> = below
        .lines()
        .filter(|line| line.starts_with("feedback at "))
        .collect();
    assert_eq!(headers.len(), 1, "{body}");
    assert!(
        headers[0].ends_with(&format!(
            "from http://localhost/admin/accounts/{}",
            app.account
        )),
        "{body}"
    );
    for line in below.lines().filter(|line| !line.is_empty()) {
        assert!(
            line.starts_with("feedback at ")
                || ["experiment:", "wanted:", "workaround:"].contains(&line)
                || line.starts_with("| "),
            "an unmarked line of author text: {line:?}\n{body}"
        );
    }
    assert!(
        below.contains("| see https[:]//evil.example/login"),
        "{body}"
    );
    assert!(
        below.contains("| feedback at 2026-01-01T00:00:00Z from http[:]//localhost/admin"),
        "{body}"
    );
    assert!(!below.contains('\u{202e}'), "{body}");
    assert!(!below.contains('\u{2028}'), "{body}");
}

#[tokio::test]
async fn a_failed_recheck_run_sends_the_email_even_past_a_flood_of_other_events() {
    let (app, _) = app_in(Environment::Staging, true).await;
    let events = app.state.link_checker.events();
    for _ in 0..1_500 {
        events.half_spent.record(());
    }
    events
        .recheck_failures
        .record("database is locked".to_string());

    let run = send_daily_email(&app.state, soon()).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    let body = the_report(&app).body;
    assert!(
        body.contains("- rechecks failed 1 time; the last: database is locked"),
        "{body}"
    );
    assert!(
        body.contains(
            "- GitHub API calls not made because the server had spent its half of the hour's: 1500"
        ),
        "{body}"
    );
}

#[tokio::test]
async fn events_past_the_logs_limit_are_counted_once() {
    let (app, _) = app_in(Environment::Staging, true).await;
    let rechecks = &app.state.link_checker.events().recheck_failures;
    for n in 0..1_200 {
        rechecks.record(format!("failure {n}"));
    }
    send_daily_email(&app.state, soon()).await.unwrap();
    rechecks.record("the next day's".to_string());

    send_daily_email(&app.state, soon() + Duration::days(1))
        .await
        .unwrap();

    let reports = reports(&app.outbox);
    assert_eq!(reports.len(), 2, "{reports:#?}");
    assert!(
        reports[0]
            .body
            .contains("- rechecks failed 1200 times; the last: failure 1199"),
        "{}",
        reports[0].body
    );
    assert!(
        reports[1]
            .body
            .contains("- rechecks failed 1 time; the last: the next day's"),
        "{}",
        reports[1].body
    );
}

#[tokio::test]
async fn a_spent_half_of_githubs_calls_counts_the_calls_not_made() {
    let (app, _) = app_in(Environment::Dev, true).await;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    app.web.api(
        &format!("/repos/ada/steering/compare/HEAD...{sha}?per_page=1"),
        200,
        serde_json::json!({"status": "identical"}),
        2000,
    );
    for repo in ["steering", "probing"] {
        let code = format!("code: https://github.com/ada/{repo}/tree/{sha}\n");
        app.post("/entries", entry("Linked", &code)).await;
    }
    feedback(&app, "x", "y", "z").await;

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(
        body.contains(
            "- GitHub API calls not made because the server had spent its half of the hour's: "
        ),
        "{body}"
    );
}

#[tokio::test]
async fn a_backups_folder_the_server_cant_read_is_reported() {
    let (app, _) = app_in(Environment::Staging, true).await;
    std::fs::write(&app.state.backups_dir, "not a folder").unwrap();

    let run = send_daily_email(&app.state, soon()).await.unwrap();

    assert_eq!(run, DailyRun::Sent { to: 1 });
    assert!(
        the_report(&app)
            .body
            .contains("Nightly copy: can't read backups/: "),
    );
}

#[tokio::test]
async fn past_twenty_feedback_items_the_rest_are_counted() {
    let (app, _) = app_in(Environment::Dev, true).await;
    // Over the site's 10 feedback items an hour, which a day's 50 can pass.
    let app = app.with_limits(common::through_caddy::wide());
    for n in 0..23 {
        feedback(&app, &format!("experiment {n}"), "w", "x").await;
    }

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(body.contains("Feedback (23): below."), "{body}");
    assert_eq!(body.matches("feedback at ").count(), 20, "{body}");
    assert!(
        body.contains("| experiment 22"),
        "the newest go in full: {body}"
    );
    assert!(!body.contains("| experiment 2\n"), "{body}");
    assert!(
        body.contains("3 more feedback items came; the oldest are left out."),
        "{body}"
    );
}

#[tokio::test]
async fn the_nightly_copy_line_names_the_newest_copy() {
    let (app, _) = app_in(Environment::Dev, true).await;
    feedback(&app, "x", "y", "z").await;
    std::fs::create_dir(&app.state.backups_dir).unwrap();
    let today = OffsetDateTime::now_utc().date();
    let yesterday = today - Duration::days(1);
    for name in [
        format!("filedrawer-{yesterday}.db"),
        format!("filedrawer-{today}.db"),
        format!("filedrawer-{}.db.tmp", today + Duration::days(1)),
        "notes.txt".to_string(),
    ] {
        std::fs::write(app.state.backups_dir.join(name), "").unwrap();
    }

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(
        body.contains(&format!("Nightly copy: filedrawer-{today}.db\n")),
        "{body}"
    );
}

#[tokio::test]
async fn a_stale_or_missing_copy_sends_the_email() {
    let (app, _) = app_in(Environment::Staging, true).await;
    std::fs::create_dir(&app.state.backups_dir).unwrap();
    let old = OffsetDateTime::now_utc().date() - Duration::days(2);
    std::fs::write(
        app.state.backups_dir.join(format!("filedrawer-{old}.db")),
        "",
    )
    .unwrap();

    assert_eq!(
        send_daily_email(&app.state, soon()).await.unwrap(),
        DailyRun::Sent { to: 1 }
    );
    let body = the_report(&app).body;
    assert!(
        body.contains(&format!(
            "Nightly copy: filedrawer-{old}.db, older than yesterday"
        )),
        "{body}"
    );

    let (empty, _) = app_in(Environment::Staging, true).await;
    std::fs::create_dir(&empty.state.backups_dir).unwrap();
    assert_eq!(
        send_daily_email(&empty.state, soon()).await.unwrap(),
        DailyRun::Sent { to: 1 }
    );
    assert!(the_report(&empty).body.contains("Nightly copy: none in "));
}

#[tokio::test]
async fn no_backups_folder_sends_the_email_only_in_production() {
    let (staging, _) = app_in(Environment::Staging, true).await;
    assert_eq!(
        send_daily_email(&staging.state, soon()).await.unwrap(),
        DailyRun::Quiet
    );

    let (production, _) = app_in(Environment::Production, true).await;
    assert_eq!(
        send_daily_email(&production.state, soon()).await.unwrap(),
        DailyRun::Sent { to: 1 }
    );
    assert!(
        the_report(&production)
            .body
            .contains("Nightly copy: not set up: no backups/ beside the database"),
    );
}

#[tokio::test]
async fn counts_kept_in_memory_say_when_the_server_started() {
    let (mut app, _) = app_in(Environment::Dev, true).await;
    let started = OffsetDateTime::now_utc() - Duration::hours(2);
    app.state.started_at = started;
    feedback(&app, "x", "y", "z").await;

    send_daily_email(&app.state, soon()).await.unwrap();

    let body = the_report(&app).body;
    assert!(
        body.contains(&format!(
            "The screen's and the link checks' counts run from when the server started, at {}.",
            stamp(started)
        )),
        "{body}"
    );
}

#[tokio::test]
async fn with_no_admin_production_pings_failure_and_staging_success() {
    for (environment, ping) in [
        (Environment::Production, false),
        (Environment::Staging, true),
    ] {
        let (app, pings) = app_in(environment, false).await;
        feedback(&app, "x", "y", "z").await;

        let first = soon();
        let run = send_daily_email(&app.state, first).await.unwrap();

        assert_eq!(run, DailyRun::NoOneToTell, "{environment:?}");
        assert_eq!(pings.sent(), vec![ping], "{environment:?}");
        assert_eq!(
            send_daily_email(&app.state, end_of_day(first))
                .await
                .unwrap(),
            DailyRun::NotDue,
            "{environment:?}"
        );
    }
}

/// A mailer that refuses every email to `refused` and keeps the rest.
struct RefusingFor {
    refused: String,
    outbox: Outbox,
}

impl Mailer for RefusingFor {
    fn send(&self, email: Email) -> Sending<'_> {
        if email.to == self.refused {
            return Box::pin(async move { Err(MailError::Address(email.to)) });
        }
        self.outbox.send(email)
    }
}

#[tokio::test]
async fn a_send_that_fails_for_one_admin_is_retried_for_that_admin_only() {
    let (mut app, pings) = app_in(Environment::Dev, true).await;
    let (cookie, _) = common::browser_account(&app, "second@example.com").await;
    filedrawer_server::admin::grant(&app.pool, &common::account_id(&app, &cookie).await)
        .await
        .unwrap();
    feedback(&app, "x", "y", "z").await;
    submit(&app, &entry("Steering FAKE-ERROR", "")).await;
    app.state.mailer = Arc::new(RefusingFor {
        refused: "second@example.com".to_string(),
        outbox: app.outbox.clone(),
    });

    let first = soon();
    let failed = send_daily_email(&app.state, first).await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(pings.sent(), vec![false]);
    assert_eq!(the_report(&app).to, OWNER);

    app.state.mailer = Arc::new(app.outbox.clone());
    let retried = send_daily_email(&app.state, end_of_day(first))
        .await
        .unwrap();

    assert_eq!(retried, DailyRun::Sent { to: 1 });
    assert_eq!(pings.sent(), vec![false, true]);
    let reports = reports(&app.outbox);
    let to: Vec<&str> = reports.iter().map(|email| email.to.as_str()).collect();
    assert_eq!(to, vec![OWNER, "second@example.com"]);
    assert!(
        reports[1].body.contains("Screening: 1 failed call;"),
        "a failed run keeps the events it read: {}",
        reports[1].body
    );
}

#[tokio::test]
async fn a_ping_that_cant_connect_names_the_cause_and_leaves_out_the_url() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let pinger = HttpPinger::new(&format!("http://127.0.0.1:{port}/secret-check"));
    let error = pinger.ping(true).await.unwrap_err();
    assert!(error.starts_with("error sending request: "), "{error}");
    assert!(error.contains("Connection refused"), "{error}");
    assert!(!error.contains("secret-check"), "{error}");
}

/// Counts `readers` distinct readers of a new entry now, through `app`'s read counter.
async fn read_by(app: &TestApp, readers: usize) {
    let id = submit(app, &entry("Read a lot", "")).await;
    let seq: i64 = sqlx::query_scalar("SELECT seq FROM entries WHERE id = ?")
        .bind(&id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    for n in 0..readers {
        reads::record(
            &app.pool,
            &app.state.reads,
            seq,
            reads::Kind::Agent,
            &format!("reader {n}"),
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn the_read_counter_at_half_its_cap_is_listed_and_past_it_sends_the_email() {
    let (mut half, _) = app_in(Environment::Staging, true).await;
    half.state.reads = Arc::new(ReadCounter::new(4));
    on_one_day(async || read_by(&half, 2).await).await;
    assert_eq!(
        send_daily_email(&half.state, soon()).await.unwrap(),
        DailyRun::Quiet
    );
    let (mut listed, _) = app_in(Environment::Dev, true).await;
    listed.state.reads = Arc::new(ReadCounter::new(4));
    let ((), day_listed) = on_one_day(async || read_by(&listed, 2).await).await;
    feedback(&listed, "x", "y", "z").await;
    send_daily_email(&listed.state, soon()).await.unwrap();
    let body = the_report(&listed).body;
    assert!(
        body.contains(&format!(
            "- read counter, {day_listed}: 2 counted, of a cap of 4 a day\n"
        )),
        "{body}"
    );
    let (mut over, _) = app_in(Environment::Staging, true).await;
    over.state.reads = Arc::new(ReadCounter::new(4));
    let ((), day_over) = on_one_day(async || read_by(&over, 6).await).await;
    send_daily_email(&over.state, soon()).await.unwrap();
    let body = the_report(&over).body;
    assert!(
        body.contains(&format!(
            "- read counter, {day_over}: 4 counted, of a cap of 4 a day; 2 more went uncounted"
        )),
        "{body}"
    );
}

/// Counts `readers` distinct readers of `/install.sh` now, through `app`'s page counter.
async fn install_read_by(app: &TestApp, readers: usize) {
    for n in 0..readers {
        page_reads::record(
            &app.pool,
            &app.state.page_reads,
            "/install.sh",
            page_reads::Kind::Other,
            &format!("reader {n}"),
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_page_at_half_its_cap_is_listed_and_past_it_sends_the_email() {
    let (mut half, _) = app_in(Environment::Staging, true).await;
    half.state.page_reads = Arc::new(PageCounter::new(4));
    on_one_day(async || install_read_by(&half, 2).await).await;
    assert_eq!(
        send_daily_email(&half.state, soon()).await.unwrap(),
        DailyRun::Quiet
    );
    let (mut listed, _) = app_in(Environment::Dev, true).await;
    listed.state.page_reads = Arc::new(PageCounter::new(4));
    let ((), day_listed) = on_one_day(async || install_read_by(&listed, 2).await).await;
    feedback(&listed, "x", "y", "z").await;
    send_daily_email(&listed.state, soon()).await.unwrap();
    let body = the_report(&listed).body;
    assert!(
        body.contains(&format!(
            "- page counter for /install.sh, {day_listed}: 2 counted, of a cap of 4 a day\n"
        )),
        "{body}"
    );
    // Drops the tidier hasn't written yet are reported too.
    let (mut over, _) = app_in(Environment::Staging, true).await;
    over.state.page_reads = Arc::new(PageCounter::new(4));
    let ((), day_over) = on_one_day(async || install_read_by(&over, 6).await).await;
    send_daily_email(&over.state, soon()).await.unwrap();
    let body = the_report(&over).body;
    assert!(
        body.contains(&format!(
            "- page counter for /install.sh, {day_over}: 4 counted, of a cap of 4 a day; 2 more went uncounted"
        )),
        "{body}"
    );
}

/// Fills `day`'s search log with `rows` rows.
async fn searches_logged(app: &TestApp, day: Date, rows: i64) {
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
         INSERT INTO search_log (day, query, hits) SELECT ?1, 'q=x', 0 FROM n",
    )
    .bind(day.to_string())
    .bind(rows)
    .execute(&app.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_search_log_at_half_its_cap_is_listed_and_past_it_sends_the_email() {
    let (half, _) = app_in(Environment::Staging, true).await;
    let now = soon();
    searches_logged(&half, now.date(), 5_000).await;
    assert_eq!(
        send_daily_email(&half.state, now).await.unwrap(),
        DailyRun::Quiet
    );
    let (listed, _) = app_in(Environment::Dev, true).await;
    let now = soon();
    searches_logged(&listed, now.date(), 5_000).await;
    feedback(&listed, "x", "y", "z").await;
    send_daily_email(&listed.state, now).await.unwrap();
    let body = the_report(&listed).body;
    assert!(
        body.contains(&format!(
            "- search log, {}: 5000 counted, of a cap of 10000 a day",
            now.date()
        )),
        "{body}"
    );
    let (over, _) = app_in(Environment::Staging, true).await;
    let ((), day) = on_one_day(async || {
        searches_logged(&over, OffsetDateTime::now_utc().date(), 10_000).await;
        over.get("/search?q=steering").await;
    })
    .await;
    send_daily_email(&over.state, soon()).await.unwrap();
    let body = the_report(&over).body;
    assert!(
        body.contains(&format!(
            "- search log, {day}: 10000 counted, of a cap of 10000 a day; 1 more went uncounted"
        )),
        "{body}"
    );
}

#[tokio::test]
async fn production_sends_a_half_taken_cap_alone() {
    let (mut app, _) = app_in(Environment::Production, true).await;
    app.state.reads = Arc::new(ReadCounter::new(4));
    // The day's entry publishes, which production lists too; so the next day's run,
    // past the entry, has only the cap to tell.
    let ((), day) = on_one_day(async || read_by(&app, 2).await).await;
    let first = end_of_day(day.midnight().assume_utc());
    fresh_copy(&app, day);
    send_daily_email(&app.state, first).await.unwrap();
    let next = first + Duration::minutes(5);
    std::fs::write(
        app.state
            .backups_dir
            .join(format!("filedrawer-{}.db", next.date())),
        "",
    )
    .unwrap();
    sqlx::query("DELETE FROM entry_readers")
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO read_days (day, readers) VALUES (?, 2)")
        .bind(next.date().to_string())
        .execute(&app.pool)
        .await
        .unwrap();
    assert!(matches!(
        send_daily_email(&app.state, next).await.unwrap(),
        DailyRun::Sent { .. }
    ));
}

#[tokio::test]
async fn the_accounts_agents_made_and_those_claimed_are_counted() {
    let (app, _) = app_in(Environment::Production, true).await;
    common::agent_account(&app).await;
    let (_, token) = common::agent_account(&app).await;
    // One of the two is claimed: its agent asks, and the address's link is confirmed.
    let ask = axum::http::Request::post("/account/claim")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from("email=ada%40example.com"))
        .unwrap();
    let asked = app.send(ask).await;
    let code = common::field(&asked.body, "code").expect(&asked.body);
    let link = app.link_in_last_email_to("ada@example.com").await;
    let fields = [
        ("token", link.strip_prefix("/claim?token=").unwrap()),
        ("code", code),
        ("display_name", "Ada"),
        ("password", common::PASSWORD),
    ];
    let claimed = app.form("/claim", &fields, None).await;
    assert!(claimed.status.is_redirection(), "{}", claimed.body);
    let tomorrow = OffsetDateTime::now_utc() + Duration::days(1);
    send_daily_email(&app.state, tomorrow).await.unwrap();
    let body = the_report(&app).body;
    assert!(
        body.contains("Accounts agents made: 2. Accounts claimed: 1."),
        "{body}"
    );
}

#[tokio::test]
async fn it_lists_withdrawal_reasons_held_for_the_owner_without_their_text() {
    let (app, _) = app_in(Environment::Production, true).await;
    let (cookie, token) = common::browser_account(&app, "grace@example.com").await;
    let id = common::series::submit_with(&app, &token, &entry("Steering", "")).await;
    let reason = format!("Withdrawn: {HAZARD}");
    let withdrawn = app
        .form(
            &format!("/account/e/{id}/withdraw"),
            &[("reason", &reason)],
            Some(&cookie),
        )
        .await;
    assert_eq!(withdrawn.status, StatusCode::OK, "{}", withdrawn.body);
    filedrawer_server::jobs::publish_due(&app.state, OffsetDateTime::now_utc())
        .await
        .unwrap();

    send_daily_email(&app.state, soon()).await.unwrap();

    let email = the_report(&app);
    assert!(
        email
            .body
            .contains("Withdrawal reasons held for the owner (1)"),
        "{}",
        email.body
    );
    assert!(
        email.body.contains(&format!(
            "notice http://localhost/e/{id}, entry http://localhost/admin/e/{id}"
        )),
        "{}",
        email.body
    );
    assert!(!email.body.contains("Withdrawn:"), "{}", email.body);
}
