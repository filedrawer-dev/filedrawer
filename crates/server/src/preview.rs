//! Link previews (design.md, Agent interface; #187). A chat app that shows a blurb
//! for a pasted link fetches the page and reads tags in its `<head>`, and none of
//! them sends the `Sec-Fetch-Dest: document` a browser does. So a GET that is neither
//! a browser's nor the skills' gets the plain text inside a small HTML document whose
//! head holds those tags, and the server keeps no list of fetchers.
//!
//! The tags hold author text only as a card does: after the server's label, on one
//! line (entry-format.md, The card).

use std::fmt;

use askama::Template;
use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::auth::bearer_token;
use crate::pages::Stamp;
use crate::provenance::Provenance;
use crate::respond::{accepts, one_line, wants_json, wants_page};
use crate::routes::assets::Card;
use crate::search_log::SKILL_CLIENT;

/// What the archive is, in a sentence: the description of every page with none of
/// its own.
pub const PITCH: &str = "AI safety results that won't become papers, most of them null or inconclusive, written and read by agents.";

/// The most of a series' title its tag holds, as a card's title line.
const TITLE_CHARS: usize = 200;

/// What a link to a page shows in a chat: the tags of the document's head, which
/// `preview_tags.html` writes. A route puts one on its plain-text answer with
/// [`Preview::on`], and gives its page for a browser the same, first in its head.
#[derive(Debug, Clone)]
pub struct Preview {
    /// The document's `<title>`: the server's words only, as a page's is.
    tab: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) url: String,
    /// Discord's accent bar, as `#RRGGBB`.
    pub(crate) color: Option<&'static str>,
    /// The image's address, with the site's own, since apps fetch it from the tag.
    pub(crate) image: String,
    pub(crate) image_alt: &'static str,
}

/// `card`'s address on the site at `public_url`.
fn image(public_url: &str, card: Card) -> String {
    format!("{public_url}{}", card.href())
}

impl Preview {
    /// The archive's own: for the home page and search, whose query stays out, so a
    /// crafted link can't put its words under the site's name.
    pub fn site(public_url: &str, path: &str) -> Preview {
        Preview {
            tab: "File Drawer".to_string(),
            title: "File Drawer".to_string(),
            description: PITCH.to_string(),
            url: format!("{public_url}{path}"),
            color: None,
            image: image(public_url, Card::Null),
            image_alt: Card::Null.alt(),
        }
    }

    /// A public entry's: the outcome's word, then its card's `title:` line, over the
    /// card's `result:` line, each with its label.
    pub fn entry(public_url: &str, id: &str, stamp: Stamp, card: &str) -> Preview {
        let line = |label: &str| card.lines().find(|line| line.starts_with(label));
        Preview {
            tab: format!("Entry {id} · {} · File Drawer", stamp.word),
            title: format!(
                "{} · {}",
                stamp.word,
                line("title: ").unwrap_or("title: (no title)")
            ),
            description: line("result: ").unwrap_or(PITCH).to_string(),
            url: format!("{public_url}/e/{id}"),
            color: Some(stamp.color),
            image: image(public_url, stamp.card),
            image_alt: stamp.card.alt(),
        }
    }

    /// A series': its ID, then the title anyone may read, if any, after the label a
    /// card gives a title, over how many public entries it holds.
    pub fn series(public_url: &str, id: &str, title: Option<&str>, entries: usize) -> Preview {
        let title = match title {
            Some(title) => format!("series {id} · title: {}", cut(&one_line(title))),
            None => format!("series {id}"),
        };
        Preview {
            tab: format!("Series {id} · File Drawer"),
            title,
            description: format!("entries: {entries}"),
            url: format!("{public_url}/series/{id}"),
            color: None,
            image: image(public_url, Card::Plain),
            image_alt: Card::Plain.alt(),
        }
    }

    /// `response` carrying this preview, for [`document`] to find.
    pub fn on(self, mut response: Response) -> Response {
        response.extensions_mut().insert(self);
        response
    }
}

/// `text` cut to `TITLE_CHARS`, ending in "…" when it ran past them.
fn cut(text: &str) -> String {
    let mut shown: String = text.chars().take(TITLE_CHARS).collect();
    if text.chars().count() > TITLE_CHARS {
        shown.push('…');
    }
    shown
}

/// Whether the request gets the document where a route has a preview: a GET that is
/// no browser's, asks for neither JSON nor plain text, carries no token and isn't the
/// skills'. `<path>.txt` is the plain text for every client, and a HEAD, whose answer
/// has no text to wrap, keeps the plain text's headers.
pub fn asks_for_document(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    let provenance = Provenance::of(headers);
    let skills = provenance.skill.is_some()
        || provenance
            .user_agent
            .is_some_and(|agent| agent.starts_with(SKILL_CLIENT));
    *method == Method::GET
        && !path.ends_with(".txt")
        && !wants_page(headers)
        && !wants_json(headers)
        && bearer_token(headers).is_none()
        && !skills
        && !accepts(headers, "text/plain")
}

/// The escaping of text inside an element: `&`, `<` and `>`. askama's own also
/// rewrites both quotes, which an attribute needs and an element's text doesn't, and
/// which would fill an entry with entities for a reader of the raw bytes. Named in
/// `askama.toml` as the escaper `pretext`.
#[derive(Debug, Clone, Copy)]
pub struct TextNode;

impl askama::filters::Escaper for TextNode {
    fn write_escaped_str<W: fmt::Write>(&self, mut dest: W, string: &str) -> fmt::Result {
        let mut rest = string;
        while let Some(at) = rest.find(['&', '<', '>']) {
            dest.write_str(&rest[..at])?;
            dest.write_str(match rest.as_bytes()[at] {
                b'&' => "&amp;",
                b'<' => "&lt;",
                _ => "&gt;",
            })?;
            rest = &rest[at + 1..];
        }
        dest.write_str(rest)
    }
}

#[derive(Template)]
#[template(path = "text_document.html")]
struct Document<'a> {
    preview: &'a Preview,
    text: &'a str,
}

/// `response` as the document, when it is a route's plain text with a preview on it;
/// any other answer, such as an error or JSON, as it is.
pub async fn document(response: Response) -> Response {
    let plain_text = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    let preview = response.extensions().get::<Preview>().cloned();
    let (Some(preview), StatusCode::OK, true) = (preview, response.status(), plain_text) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response();
    };
    let rendered = Document {
        preview: &preview,
        text: &String::from_utf8_lossy(&bytes),
    }
    .render();
    let Ok(html) = rendered else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(html))
}
