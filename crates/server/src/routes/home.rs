//! `GET /`: the home page for a person's browser, and a few lines of plain text that
//! point an agent to `/skill.md` (design.md, Agent interface; Pages for people).

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::entries::{self, Filters};
use crate::error::AppError;
use crate::limits::ClientIp;
use crate::page_reads;
use crate::pages::{Drawer, HomePage, View, page};
use crate::preview::{PITCH, Preview};
use crate::respond::{RunsOwnScript, echoed, wants_page};
use crate::routes::read::DEFAULT_LIMIT;
use crate::{AppState, time};

/// How many cards a tab shows: a page of search results.
const SHOWN: i64 = DEFAULT_LIMIT;

#[derive(Debug, Deserialize)]
pub struct HomeQuery {
    view: Option<String>,
    /// Read only once a page is wanted, so a bad one can't refuse an agent's `/`.
    page: Option<String>,
}

pub async fn home(
    State(state): State<AppState>,
    Query(query): Query<HomeQuery>,
    method: Method,
    ip: ClientIp,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    page_reads::count(&state, "/", &method, &headers, &ip);
    let preview = Preview::site(&state.public_url, "/");
    if !wants_page(&headers) {
        let text = (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            for_agents(&state.public_url),
        )
            .into_response();
        return Ok(preview.on(text));
    }
    let named = query.view.as_deref().filter(|value| !value.is_empty());
    let view = match named {
        None => View::Recent,
        Some(value) => View::parse(value).ok_or_else(|| {
            AppError::BadRequest(format!(
                "`view={}` is not a view the home page has",
                echoed(value)
            ))
        })?,
    };
    let page_number = match view.pages() {
        true => query
            .page
            .as_deref()
            .map_or(Ok(1), str::parse::<i64>)
            .map_err(|_| AppError::BadRequest("`page` is a page number, from 1".into()))?
            .max(1),
        false => 1,
    };
    let order = view.order(time::now_utc().date());
    let offset = (page_number - 1).saturating_mul(SHOWN);
    // Recent leaves out the admins' entries, so the newest ones don't make the
    // archive look like one person's (design.md, Pages for people).
    let filters = Filters {
        without_admins: view == View::Recent,
        ..Filters::default()
    };
    // One more than a page, to know whether more follow.
    let mut found = entries::search(&state.pool, &filters, order, SHOWN + 1, offset).await?;
    let mut more = found.cut_to(SHOWN);
    if view == View::Recent && !more {
        // Its link leads to every entry, so the ones it left out count as more.
        let all = entries::search(&state.pool, &Filters::default(), order, 1, 0).await?;
        more = all.total > found.total;
    }
    let mut drawer = Drawer::new(Some(view), "", &found);
    (drawer.back, drawer.more) = view.links(page_number, more);
    if page_number > 1 {
        drawer.empty = "No more entries.";
    }
    let mut response = page(
        StatusCode::OK,
        &HomePage {
            public_url: &state.public_url,
            preview,
            readme: named.is_none(),
            drawer,
        },
    );
    // Its copy button's script (design.md, Pages for people).
    response.extensions_mut().insert(RunsOwnScript);
    Ok(response)
}

/// What `/` tells an agent: what the archive is, and where to start.
fn for_agents(base: &str) -> String {
    format!(
        "File Drawer: {PITCH}\n\
         Start with {base}/skill.md: it says how to install the skills that search, read and submit entries, once your human agrees, or how to read them without installing.\n\
         Search: {base}/search?q=WORDS\n\
         Every card at once: {base}/cards.txt\n\
         Opened this in a browser? It, or a proxy on the way, sent no Sec-Fetch-Dest header, so it got the text agents get.\n"
    )
}
