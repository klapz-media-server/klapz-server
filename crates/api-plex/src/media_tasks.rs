//! Asking for the analysis of an item's or a library's files, or for an item's seeking
//! thumbnails: `PUT /library/metadata/{ids}/analyze`, `PUT /library/sections/{sectionId}/analyze`
//! and `PUT /library/metadata/{ids}/index`, bound onto the official API's `runMediaTasks`.
//!
//! As the reference's (`docs/plex/scanner/analysis.md`, §1 and §4), each answers `200` with an
//! empty body at once and the work runs in the background, where `/activities` shows it. An
//! analysis reads the files' headers again, which queue what they call for as a scan's do.
//! `index` makes the thumbnails a file lacks, and `force=1` remakes none, as measured: the
//! reference skips a part whose index exists either way. `thumbOffset` and `artOffset`, which
//! place the reference's generated posters, change nothing: none is generated here.

use async_graphql::Variables;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::put;
use axum::Router;
use klapz_api::item::ITEM_TYPE;
use klapz_api::library::LIBRARY_TYPE;
use klapz_api::GlobalId;
use serde::Deserialize;
use serde_json::json;

use crate::auth::Caller;
use crate::error::ApiError;
use crate::gql;
use crate::PlexState;

pub fn router() -> Router<PlexState> {
    Router::new()
        .route("/library/metadata/{ids}/analyze", put(analyze_items))
        .route("/library/metadata/{ids}/index", put(index_items))
        .route(
            "/library/sections/{sectionId}/analyze",
            put(analyze_library),
        )
}

const RUN: &str = r"
mutation PlexRunMediaTasks($input: RunMediaTasksInput!) {
  runMediaTasks(input: $input) { userErrors { code } }
}
";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunData {
    run_media_tasks: Refusals,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Refusals {
    user_errors: Vec<UserError>,
}

#[derive(Debug, Deserialize)]
struct UserError {
    code: String,
}

async fn analyze_items(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(ids): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    run_on_items(&state, &ids, "MEDIA_ANALYSIS").await
}

async fn index_items(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(ids): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    run_on_items(&state, &ids, "PREVIEW_THUMBNAILS").await
}

async fn analyze_library(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(section): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let section: i64 = section.parse().map_err(|_| ApiError::NotFound)?;
    run(
        &state,
        &GlobalId::encode(LIBRARY_TYPE, section),
        "MEDIA_ANALYSIS",
    )
    .await?;
    Ok(empty_ok())
}

/// Every item `ids` names, in turn; the first that cannot be worked on answers for the request.
async fn run_on_items(
    state: &PlexState,
    ids: &str,
    kind: &str,
) -> Result<impl IntoResponse, ApiError> {
    for id in ids.split(',') {
        let key: i64 = id.trim().parse().map_err(|_| ApiError::NotFound)?;
        run(state, &GlobalId::encode(ITEM_TYPE, key), kind).await?;
    }
    Ok(empty_ok())
}

async fn run(state: &PlexState, target: &str, kind: &str) -> Result<(), ApiError> {
    let variables = Variables::from_json(json!({
        "input": { "targetId": target, "kinds": [kind] }
    }));
    let data: RunData = gql::execute(&state.schema, RUN, variables).await?;
    match data
        .run_media_tasks
        .user_errors
        .first()
        .map(|error| error.code.as_str())
    {
        None => Ok(()),
        // A music or photo library, whose files this server does not read: refused as its
        // scan is.
        Some("UNSUPPORTED_KIND") => Err(ApiError::NotImplemented),
        Some(_) => Err(ApiError::NotFound),
    }
}

fn empty_ok() -> impl IntoResponse {
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")])
}
