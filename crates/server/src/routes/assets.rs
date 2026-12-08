//! The pages' stylesheet, fonts and icon, the home page's script, and the cards link
//! previews show, compiled in, so no page loads anything from another host
//! (design.md, Pages for people). Courier Prime is under the SIL Open Font License
//! 1.1, served beside the fonts as `/static/fonts/OFL.txt`. `bin/site-images` writes
//! the icon and the cards.

use std::sync::LazyLock;

use axum::extract::Path;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

use crate::error::AppError;

const STYLESHEET: &str = include_str!("../../static/site.css");

/// The home page's copy button, the one script any page runs.
const COPY_SCRIPT: &str = include_str!("../../static/copy.js");

/// Each file under `/static/fonts/`, by the name it is served at. A font's name
/// carries its `@fontsource/courier-prime` version, so a new version gets a new URL.
const FONTS: &[(&str, &[u8])] = &[
    (
        "courier-prime-5.2.8-latin-400-normal.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-400-normal.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-400-italic.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-400-italic.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-700-normal.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-700-normal.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-700-italic.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-700-italic.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-ext-400-normal.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-ext-400-normal.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-ext-400-italic.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-ext-400-italic.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-ext-700-normal.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-ext-700-normal.woff2"),
    ),
    (
        "courier-prime-5.2.8-latin-ext-700-italic.woff2",
        include_bytes!("../../static/fonts/courier-prime-latin-ext-700-italic.woff2"),
    ),
    ("OFL.txt", include_bytes!("../../static/fonts/OFL.txt")),
];

/// The pages' icon: a drawer front.
const LOGO: &str = include_str!("../../static/logo.svg");

/// The icon for an iPhone's home screen, which takes no SVG: 180 px, square corners.
const TOUCH_ICON: &[u8] = include_bytes!("../../static/logo-180.png");

/// The image a link preview shows: an index card with the outcome's stamp, or with
/// none (design.md, Agent interface).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Null,
    Inconclusive,
    Effect,
    Mixed,
    /// No stamp: for a series, and an outcome the server doesn't recognize.
    Plain,
}

impl Card {
    const ALL: [Card; 5] = [
        Card::Null,
        Card::Inconclusive,
        Card::Effect,
        Card::Mixed,
        Card::Plain,
    ];

    /// Every card's size in pixels, which the preview's tags give.
    pub const WIDTH: u32 = 1200;
    pub const HEIGHT: u32 = 630;

    /// The card's name under `/static/preview/`, its PNG, and what it shows, for a
    /// reader who can't see it.
    fn parts(self) -> (&'static str, &'static [u8], &'static str) {
        match self {
            Card::Null => (
                "null.png",
                include_bytes!("../../static/preview/null.png"),
                "File Drawer index card, stamped NULL",
            ),
            Card::Inconclusive => (
                "inconclusive.png",
                include_bytes!("../../static/preview/inconclusive.png"),
                "File Drawer index card, stamped INCONCLUSIVE",
            ),
            Card::Effect => (
                "effect.png",
                include_bytes!("../../static/preview/effect.png"),
                "File Drawer index card, stamped EFFECT",
            ),
            Card::Mixed => (
                "mixed.png",
                include_bytes!("../../static/preview/mixed.png"),
                "File Drawer index card, stamped MIXED",
            ),
            Card::Plain => (
                "plain.png",
                include_bytes!("../../static/preview/plain.png"),
                "File Drawer index card",
            ),
        }
    }

    fn file(self) -> &'static str {
        self.parts().0
    }

    fn png(self) -> &'static [u8] {
        self.parts().1
    }

    pub fn alt(self) -> &'static str {
        self.parts().2
    }

    /// Where the card is served, from the site's root.
    pub fn href(self) -> &'static str {
        // `ALL` lists the cards in the order the enum declares them.
        &CARD_HREFS[self as usize]
    }
}

/// A year: the files never change at a URL, since the stylesheet's, the script's and
/// the images' carry their hash and the fonts' names their version. The license's
/// never changes.
const FOREVER: &str = "public, max-age=31536000, immutable";

/// `path` with a hash of `bytes`, the file served there, so a new build's pages never
/// get an old copy from a browser's cache.
fn hashed_href(path: &str, bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hash: String = digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{path}?v={hash}")
}

static STYLESHEET_HREF: LazyLock<String> =
    LazyLock::new(|| hashed_href("/static/site.css", STYLESHEET.as_bytes()));

static COPY_SCRIPT_HREF: LazyLock<String> =
    LazyLock::new(|| hashed_href("/static/copy.js", COPY_SCRIPT.as_bytes()));

static LOGO_HREF: LazyLock<String> =
    LazyLock::new(|| hashed_href("/static/logo.svg", LOGO.as_bytes()));

static TOUCH_ICON_HREF: LazyLock<String> =
    LazyLock::new(|| hashed_href("/static/logo-180.png", TOUCH_ICON));

/// Each card's href, in `Card::ALL`'s order.
static CARD_HREFS: LazyLock<Vec<String>> = LazyLock::new(|| {
    Card::ALL
        .iter()
        .map(|card| hashed_href(&format!("/static/preview/{}", card.file()), card.png()))
        .collect()
});

/// Where pages link the stylesheet.
pub fn stylesheet_href() -> &'static str {
    &STYLESHEET_HREF
}

/// Where the home page links its copy button's script.
pub fn copy_script_href() -> &'static str {
    &COPY_SCRIPT_HREF
}

/// Where pages link their icon.
pub fn logo_href() -> &'static str {
    &LOGO_HREF
}

/// Where pages link the icon an iPhone's home screen shows.
pub fn touch_icon_href() -> &'static str {
    &TOUCH_ICON_HREF
}

pub async fn logo() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, FOREVER),
        ],
        LOGO,
    )
        .into_response()
}

pub async fn touch_icon() -> Response {
    png(TOUCH_ICON)
}

pub async fn card(Path(name): Path<String>) -> Result<Response, AppError> {
    let card = Card::ALL
        .into_iter()
        .find(|card| card.file() == name)
        .ok_or(AppError::NotFound)?;
    Ok(png(card.png()))
}

fn png(bytes: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, FOREVER),
        ],
        bytes,
    )
        .into_response()
}

pub async fn stylesheet() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, FOREVER),
        ],
        STYLESHEET,
    )
        .into_response()
}

pub async fn copy_script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, FOREVER),
        ],
        COPY_SCRIPT,
    )
        .into_response()
}

pub async fn font(Path(name): Path<String>) -> Result<Response, AppError> {
    let (_, bytes) = FONTS
        .iter()
        .find(|(font, _)| *font == name)
        .ok_or(AppError::NotFound)?;
    let kind = if name.ends_with(".woff2") {
        "font/woff2"
    } else {
        "text/plain; charset=utf-8"
    };
    Ok((
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, FOREVER),
        ],
        *bytes,
    )
        .into_response())
}
