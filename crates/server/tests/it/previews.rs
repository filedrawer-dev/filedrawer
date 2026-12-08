//! Seam: the router, for what a client that is neither a browser nor the skills
//! gets from `/`, `/search`, `/e/<id>` and `/series/<id>`: the plain text inside an
//! HTML document whose head holds the tags link previews read (design.md, Agent
//! interface; #187).

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::series::{citing, create};
use common::{Reply, TestApp, entry, id_in, test_app};

/// The request headers each preview fetcher is documented, or seen in its source, to
/// send; none sends `Sec-Fetch-Dest` (#187's sources).
const FETCHERS: &[(&str, &[(&str, &str)])] = &[
    ("no headers at all", &[]),
    ("WhatsApp", &[("user-agent", "WhatsApp/2.23.20.0 A")]),
    ("Signal", &[("user-agent", "WhatsApp/2")]),
    (
        "Signal Desktop",
        &[
            ("user-agent", "WhatsApp/2"),
            ("accept", "text/html,application/xhtml+xml"),
        ],
    ),
    (
        "Discord",
        &[(
            "user-agent",
            "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)",
        )],
    ),
    (
        "Slack",
        &[
            (
                "user-agent",
                "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)",
            ),
            ("range", "bytes=0-32768"),
        ],
    ),
    ("X", &[("user-agent", "Twitterbot/1.0")]),
    (
        "Facebook",
        &[
            (
                "user-agent",
                "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)",
            ),
            ("range", "bytes=0-524288"),
        ],
    ),
    (
        "Mastodon",
        &[
            (
                "user-agent",
                "Mastodon/4.5.0 (http.rb/5.3.1; +https://example.social/) Bot",
            ),
            ("accept", "text/html"),
        ],
    ),
    (
        "Bluesky",
        &[(
            "user-agent",
            "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; Bluesky Cardyb/1.1; +mailto:support@bsky.app) Chrome/100.0.0.0 Safari/537.36",
        )],
    ),
    ("curl", &[("user-agent", "curl/8.14.1"), ("accept", "*/*")]),
];

fn request(path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::get(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).unwrap()
}

fn header<'a>(reply: &'a Reply, name: &str) -> &'a str {
    reply
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

/// The document's head and the text inside its `<pre><code>`, entities undone.
fn parts(reply: &Reply) -> (&str, String) {
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        header(reply, "content-type").starts_with("text/html"),
        "{reply:?}"
    );
    let (head, rest) = reply
        .body
        .split_once("</head><body><pre><code>")
        .unwrap_or_else(|| panic!("no head before the text:\n{}", reply.body));
    let text = rest
        .strip_suffix("</code></pre>")
        .unwrap_or_else(|| panic!("the document doesn't end with its text:\n{}", reply.body));
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    (head, text)
}

/// The `content` of the head's one tag for `property`, as written.
fn tag<'a>(head: &'a str, property: &str) -> &'a str {
    let open = format!("<meta property=\"{property}\" content=\"");
    let mut found = head.split(open.as_str());
    found.next();
    let value = found
        .next()
        .unwrap_or_else(|| panic!("no {property} in the head:\n{head}"));
    assert!(
        found.next().is_none(),
        "{property} twice in the head:\n{head}"
    );
    value.split_once("\">").unwrap().0
}

async fn series_with_an_entry(app: &TestApp) -> String {
    let (series, _) = create(app, &app.token).await;
    let held = app
        .post("/entries", citing("First", &format!("{series}@1"), ""))
        .await;
    let id = id_in(&held.body);
    app.post(&format!("/e/{id}/publish"), "").await;
    series
}

#[tokio::test]
async fn every_fetchers_request_gets_a_document_with_the_tags_in_its_head() {
    let app = test_app().await;
    let id = app.submit(&entry("A steering result", "")).await;
    let series = series_with_an_entry(&app).await;
    let paths = [
        "/".to_string(),
        "/search".to_string(),
        "/search?q=steering".to_string(),
        format!("/e/{id}"),
        format!("/series/{series}"),
    ];
    for path in &paths {
        let text = app.get(path).await;
        assert!(
            header(&text, "content-type").starts_with("text/plain"),
            "{path}: {text:?}"
        );
        for (fetcher, headers) in FETCHERS {
            let reply = app.send(request(path, headers)).await;
            let (head, body) = parts(&reply);
            assert_eq!(body, text.body, "{fetcher} {path}: the text agents get");
            assert!(
                head.starts_with("<!doctype html>"),
                "{fetcher} {path}: {head}"
            );
            assert!(!tag(head, "og:title").is_empty(), "{fetcher} {path}");
            assert!(!tag(head, "og:description").is_empty(), "{fetcher} {path}");
            assert!(
                tag(head, "og:url").starts_with(common::PUBLIC_URL),
                "{fetcher} {path}: {head}"
            );
            assert!(
                header(&reply, "content-security-policy").contains("default-src 'none'"),
                "{fetcher} {path}: {reply:?}"
            );
        }
    }
}

#[tokio::test]
async fn an_entrys_tags_are_its_cards_lines_behind_the_servers_labels() {
    let app = test_app().await;
    let id = app.submit(&entry("A steering result", "")).await;
    let reply = app.send(request(&format!("/e/{id}"), &[])).await;
    let (head, _) = parts(&reply);
    assert_eq!(tag(head, "og:title"), "null · title: A steering result");
    // The card is indented in the plain text, under `card:`.
    let text = app.get(&format!("/e/{id}")).await.body;
    let result = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("  ")
                .filter(|line| line.starts_with("result: "))
        })
        .unwrap_or_else(|| panic!("no result line in the card:\n{text}"));
    assert!(result.contains("interval includes 0"), "{result}");
    assert_eq!(tag(head, "og:description"), result);
    assert_eq!(
        tag(head, "og:url"),
        format!("{}/e/{id}", common::PUBLIC_URL)
    );
    assert!(
        head.contains(&format!("<title>Entry {id} · null · File Drawer</title>")),
        "{head}"
    );
    assert!(
        head.contains("<meta name=\"theme-color\" content=\"#c4453a\">"),
        "{head}"
    );
}

#[tokio::test]
async fn a_seriess_title_follows_the_servers_label_and_the_home_page_gives_the_pitch() {
    let app = test_app().await;
    let series = series_with_an_entry(&app).await;
    let reply = app.send(request(&format!("/series/{series}"), &[])).await;
    let (head, _) = parts(&reply);
    assert_eq!(
        tag(head, "og:title"),
        format!("series {series} · title: Layer sweep")
    );
    assert_eq!(tag(head, "og:description"), "entries: 1");
    assert_eq!(
        tag(head, "og:url"),
        format!("{}/series/{series}", common::PUBLIC_URL)
    );

    let (unread, _) = create(&app, &app.token).await;
    let reply = app.send(request(&format!("/series/{unread}"), &[])).await;
    let (head, _) = parts(&reply);
    assert_eq!(
        tag(head, "og:title"),
        format!("series {unread}"),
        "a title nobody may read yet stays out"
    );

    for path in ["/", "/search?q=steering"] {
        let reply = app.send(request(path, &[])).await;
        let (head, _) = parts(&reply);
        assert_eq!(tag(head, "og:title"), "File Drawer", "{path}");
        assert!(
            tag(head, "og:description")
                .starts_with("AI safety results that won&#39;t become papers"),
            "{path}: {head}"
        );
        assert!(
            !head.contains("steering"),
            "{path}: the query stays out: {head}"
        );
    }
}

#[tokio::test]
async fn an_entrys_text_can_forge_no_tag_and_run_no_script() {
    let app = test_app().await;
    let forged = "</code></pre></body><head><meta property=\"og:title\" content=\"FORGED\"><script>alert(1)</script> a < b && c > d &amp;";
    let source = entry("Say \"hi\" to <b> & 'co'", "").replace("not recorded", forged);
    let id = app.submit(&source).await;
    let reply = app.send(request(&format!("/e/{id}"), &[])).await;
    let (head, body) = parts(&reply);
    assert_eq!(
        tag(head, "og:title"),
        "null · title: Say &#34;hi&#34; to &#60;b&#62; &#38; &#39;co&#39;"
    );
    assert_eq!(
        reply.body.matches("<meta property=\"og:title\"").count(),
        1,
        "{}",
        reply.body
    );
    assert!(!reply.body.contains("<script"), "{}", reply.body);
    assert_eq!(reply.body.matches("</code>").count(), 1, "{}", reply.body);
    assert!(body.contains(forged), "the text itself is whole: {body}");
    let text = app.get(&format!("/e/{id}.txt")).await;
    assert_eq!(body, text.body);
}

#[tokio::test]
async fn the_skills_a_token_and_an_accept_of_plain_text_keep_the_plain_text() {
    let app = test_app().await;
    let id = app.submit(&entry("A steering result", "")).await;
    let path = format!("/e/{id}");
    let bearer = format!("Bearer {}", app.token);
    let asks: &[(&str, &[(&str, &str)])] = &[
        (
            "the skills' User-Agent",
            &[(
                "user-agent",
                "filedrawer-skill (claude-code; claude-fable-5)",
            )],
        ),
        (
            "the skills' header",
            &[("x-filedrawer-skill", "filedrawer-search/20")],
        ),
        ("a token", &[("authorization", bearer.as_str())]),
        ("Accept: text/plain", &[("accept", "text/plain")]),
        (
            "text/plain among others",
            &[("accept", "text/plain;q=0.9, */*;q=0.1")],
        ),
    ];
    let expected = app.get(&format!("{path}.txt")).await.body;
    for (who, headers) in asks {
        for path in [path.as_str(), "/", "/search"] {
            let reply = app.send(request(path, headers)).await;
            assert!(
                header(&reply, "content-type").starts_with("text/plain"),
                "{who} {path}: {reply:?}"
            );
        }
        let reply = app.send(request(&path, headers)).await;
        assert_eq!(reply.body, expected, "{who}");
    }

    let refused = app
        .send(request(&path, &[("accept", "text/plain;q=0")]))
        .await;
    assert!(
        header(&refused, "content-type").starts_with("text/html"),
        "an Accept that refuses text/plain doesn't ask for it: {refused:?}"
    );
    let txt = app.send(request(&format!("{path}.txt"), &[])).await;
    assert!(
        header(&txt, "content-type").starts_with("text/plain"),
        "{txt:?}"
    );
    for accept in ["application/json", "application/json, text/plain, */*"] {
        let json = app.send(request(&path, &[("accept", accept)])).await;
        assert!(
            header(&json, "content-type").starts_with("application/json"),
            "{accept}: {json:?}"
        );
    }
}

#[tokio::test]
async fn only_a_get_of_a_route_with_a_preview_answers_with_the_document() {
    let app = test_app().await;
    let head = Request::head("/").body(Body::empty()).unwrap();
    let head = app.send(head).await;
    assert!(
        header(&head, "content-type").starts_with("text/plain"),
        "a HEAD has no text to put in a document: {head:?}"
    );
    for path in [
        "/e/nosuchentry",
        "/series/s-nosuchone",
        "/search?outcome=bogus",
    ] {
        let reply = app.send(request(path, &[])).await;
        assert!(reply.status.is_client_error(), "{path}: {reply:?}");
        assert!(
            header(&reply, "content-type").starts_with("text/plain"),
            "{path}: {reply:?}"
        );
    }
    for path in ["/tags", "/cards.txt", "/skill.md"] {
        let reply = app.send(request(path, &[])).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}");
        assert!(
            !header(&reply, "content-type").starts_with("text/html"),
            "{path}: {reply:?}"
        );
    }
    let posted = app.post("/entries", entry("Another result", "")).await;
    assert!(
        header(&posted, "content-type").starts_with("text/plain"),
        "{posted:?}"
    );
}

#[tokio::test]
async fn every_answer_varies_on_the_user_agent_too() {
    let app = test_app().await;
    for reply in [app.get("/").await, app.send(request("/", &[])).await] {
        let vary = header(&reply, "vary").to_ascii_lowercase();
        for name in ["sec-fetch-dest", "accept", "user-agent"] {
            assert!(vary.contains(name), "{vary:?}");
        }
    }
}

#[tokio::test]
async fn the_accent_color_is_the_one_the_stylesheet_stamps_the_outcome_in() {
    let app = test_app().await;
    let css = std::fs::read_to_string(common::crate_path("static/site.css")).unwrap();
    for (outcome, token) in [
        ("no_effect", "--stamp"),
        ("inconclusive", "--inc"),
        ("effect", "--eff"),
        ("mixed", "--dim"),
    ] {
        let source = entry("A steering result", "")
            .replace("outcome: no_effect", &format!("outcome: {outcome}"));
        let id = app.submit(&source).await;
        let reply = app.send(request(&format!("/e/{id}"), &[])).await;
        let (head, _) = parts(&reply);
        let color = head
            .split_once("<meta name=\"theme-color\" content=\"")
            .unwrap_or_else(|| panic!("{outcome}: no theme-color: {head}"))
            .1
            .split_once('"')
            .unwrap()
            .0;
        // The light tokens come first in the stylesheet, the dark ones after.
        let light = css
            .split_once(&format!("{token}: "))
            .unwrap_or_else(|| panic!("site.css has no {token}"))
            .1
            .split_once(';')
            .unwrap()
            .0;
        assert_eq!(color, light, "{outcome}");
    }
}

/// The card `path`'s document names as its image: the file's name under
/// `/static/preview/`, and its alt text.
async fn card_of(app: &TestApp, path: &str) -> (String, String) {
    let reply = app.send(request(path, &[])).await;
    let (head, _) = parts(&reply);
    let name = tag(head, "og:image")
        .strip_prefix(&format!("{}/static/preview/", common::PUBLIC_URL))
        .unwrap_or_else(|| panic!("{path}: the image isn't one of the site's cards: {head}"))
        .split_once("?v=")
        .unwrap_or_else(|| panic!("{path}: the image's address has no hash: {head}"))
        .0
        .to_string();
    (name, tag(head, "og:image:alt").to_string())
}

#[tokio::test]
async fn every_preview_names_a_large_card_the_site_serves_as_a_png_of_that_size() {
    let app = test_app().await;
    let id = app.submit(&entry("A steering result", "")).await;
    let series = series_with_an_entry(&app).await;
    for path in [
        "/".to_string(),
        "/search?q=steering".to_string(),
        format!("/e/{id}"),
        format!("/series/{series}"),
    ] {
        let reply = app.send(request(&path, &[])).await;
        let (head, _) = parts(&reply);
        assert!(
            head.contains("<meta name=\"twitter:card\" content=\"summary_large_image\">"),
            "{path}: {head}"
        );
        // Apps fetch the image from the tag alone, so it holds the site's address.
        let address = tag(head, "og:image");
        let local = address
            .strip_prefix(common::PUBLIC_URL)
            .unwrap_or_else(|| panic!("{path}: the image is on another site: {address}"));
        let (status, headers, bytes) = app.file(local).await;
        assert_eq!(status, StatusCode::OK, "{path}: {local}");
        assert_eq!(headers["content-type"], "image/png", "{path}");
        assert!(
            headers["cache-control"]
                .to_str()
                .unwrap()
                .contains("immutable"),
            "{path}: {headers:?}"
        );
        let (width, height) = common::png_size(&bytes);
        assert_eq!((width, height), (1200, 630), "{path}");
        assert_eq!(tag(head, "og:image:width"), width.to_string(), "{path}");
        assert_eq!(tag(head, "og:image:height"), height.to_string(), "{path}");
        // WhatsApp shows no image of 600 KB or more (#187).
        assert!(bytes.len() < 600_000, "{path}: {} bytes", bytes.len());
        // The icon is for browsers' pages: this head stays short for agents.
        assert!(!head.contains("rel=\"icon\""), "{path}: {head}");
    }
}

#[tokio::test]
async fn an_entrys_card_carries_its_outcomes_stamp_and_a_page_with_no_one_outcome_has_none() {
    let app = test_app().await;
    for (outcome, card, alt) in [
        (
            "no_effect",
            "null.png",
            "File Drawer index card, stamped NULL",
        ),
        (
            "inconclusive",
            "inconclusive.png",
            "File Drawer index card, stamped INCONCLUSIVE",
        ),
        (
            "effect",
            "effect.png",
            "File Drawer index card, stamped EFFECT",
        ),
        (
            "mixed",
            "mixed.png",
            "File Drawer index card, stamped MIXED",
        ),
    ] {
        let source = entry("A steering result", "")
            .replace("outcome: no_effect", &format!("outcome: {outcome}"));
        let id = app.submit(&source).await;
        assert_eq!(
            card_of(&app, &format!("/e/{id}")).await,
            (card.to_string(), alt.to_string()),
            "{outcome}"
        );
    }
    // An outcome the format doesn't name is stamped "unrecognized", which no card says.
    let source = entry("A steering result", "").replace("outcome: no_effect", "outcome: sideways");
    let id = app.submit(&source).await;
    assert_eq!(card_of(&app, &format!("/e/{id}")).await.0, "plain.png");
    // The archive's own pages lead with nulls, as its pitch does.
    for path in ["/", "/search"] {
        assert_eq!(card_of(&app, path).await.0, "null.png", "{path}");
    }
    let series = series_with_an_entry(&app).await;
    assert_eq!(
        card_of(&app, &format!("/series/{series}")).await,
        (
            "plain.png".to_string(),
            "File Drawer index card".to_string()
        )
    );
}

#[tokio::test]
async fn each_card_is_a_file_of_its_own_and_no_other_name_answers() {
    let app = test_app().await;
    let mut seen = Vec::new();
    for name in ["null", "inconclusive", "effect", "mixed", "plain"] {
        let (status, _, bytes) = app.file(&format!("/static/preview/{name}.png")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert!(!seen.contains(&bytes), "{name} is another card's image");
        seen.push(bytes);
    }
    for path in ["/static/preview/unknown.png", "/static/preview/null.svg"] {
        assert_eq!(app.file(path).await.0, StatusCode::NOT_FOUND, "{path}");
    }
}

/// The document's tags, from the first after its `<title>` to the end of its head.
fn tags_of(head: &str) -> &str {
    head.split_once("</title>")
        .unwrap_or_else(|| panic!("no title in the head:\n{head}"))
        .1
}

#[tokio::test]
async fn a_browsers_page_carries_the_documents_tags_first_in_its_head() {
    let app = test_app().await;
    let id = app.submit(&entry("A steering result", "")).await;
    let series = series_with_an_entry(&app).await;
    let paths = [
        "/".to_string(),
        "/search?q=steering".to_string(),
        format!("/e/{id}"),
        format!("/series/{series}"),
    ];
    for path in &paths {
        let document = app.send(request(path, &[])).await;
        let (head, _) = parts(&document);
        let tags = tags_of(head);
        let page = app
            .send(request(path, &[("sec-fetch-dest", "document")]))
            .await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(
            header(&page, "content-type").starts_with("text/html"),
            "{path}: {page:?}"
        );
        let first = format!(
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n{tags}\n"
        );
        assert!(
            page.body.starts_with(&first),
            "{path}: the page's head doesn't open with the document's tags {tags}:\n{}",
            page.body
        );
    }

    let terms = app
        .send(request("/terms", &[("sec-fetch-dest", "document")]))
        .await;
    assert_eq!(terms.status, StatusCode::OK, "{}", terms.body);
    assert!(
        !terms.body.contains("property=\"og:"),
        "a page with no preview has no tags: {}",
        terms.body
    );
}
