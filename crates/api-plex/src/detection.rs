//! `PUT /library/metadata/{ids}/intro` and `…/credits`: an item's intros or credits looked for
//! again, bound onto the official API's `detectMarkers`.
//!
//! As on the reference, each answers `200` with an empty body at once and detection runs in the
//! background (`docs/plex/scanner/analysis.md`, §6 and §7); `force=1` replaces what was found. An
//! episode's intro answers `404`, as measured: the reference finds intros on a season or a
//! series, never on one episode. A library whose detection is off answers `403`, as the
//! reference's test libraries, which have no such setting, answered `…/credits`. `threshold`,
//! which tunes the reference's comparison, and `manual` change nothing here.

use async_graphql::Variables;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::put;
use axum::Router;
use klapz_api::item::ITEM_TYPE;
use klapz_api::GlobalId;
use serde::Deserialize;
use serde_json::json;

use crate::auth::Caller;
use crate::error::ApiError;
use crate::gql;
use crate::PlexState;

pub fn router() -> Router<PlexState> {
    Router::new()
        .route("/library/metadata/{ids}/intro", put(intro))
        .route("/library/metadata/{ids}/credits", put(credits))
}

#[derive(Debug, Deserialize)]
struct DetectParams {
    force: Option<String>,
}

const ITEM_KIND: &str = r"
query PlexDetectedItem($id: ID!) { node(id: $id) { __typename } }
";

const DETECT: &str = r"
mutation PlexDetectMarkers($input: DetectMarkersInput!) {
  detectMarkers(input: $input) { userErrors { code } }
}
";

#[derive(Debug, Deserialize)]
struct KindData {
    node: Option<Typed>,
}

#[derive(Debug, Deserialize)]
struct Typed {
    #[serde(rename = "__typename")]
    typename: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetectData {
    detect_markers: Refusals,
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

async fn intro(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(ids): Path<String>,
    Query(params): Query<DetectParams>,
) -> Result<impl IntoResponse, ApiError> {
    detect(&state, &ids, "INTRO", &params).await
}

async fn credits(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(ids): Path<String>,
    Query(params): Query<DetectParams>,
) -> Result<impl IntoResponse, ApiError> {
    detect(&state, &ids, "CREDITS", &params).await
}

async fn detect(
    state: &PlexState,
    ids: &str,
    kind: &str,
    params: &DetectParams,
) -> Result<impl IntoResponse, ApiError> {
    let force = params.force.as_deref() == Some("1");
    for id in ids.split(',') {
        let id = GlobalId::encode(
            ITEM_TYPE,
            id.trim().parse().map_err(|_| ApiError::NotFound)?,
        );
        let variables = Variables::from_json(json!({ "id": id }));
        let item: KindData = gql::execute(&state.schema, ITEM_KIND, variables).await?;
        let typename = item.node.ok_or(ApiError::NotFound)?.typename;
        if kind == "INTRO" && typename == "Episode" {
            return Err(ApiError::NotFound);
        }
        let variables = Variables::from_json(json!({
            "input": { "itemId": id, "kinds": [kind], "force": force }
        }));
        let data: DetectData = gql::execute(&state.schema, DETECT, variables).await?;
        match data
            .detect_markers
            .user_errors
            .first()
            .map(|error| error.code.as_str())
        {
            None => {}
            Some("DETECTION_DISABLED") => return Err(ApiError::Forbidden),
            Some(_) => return Err(ApiError::NotFound),
        }
    }
    Ok((StatusCode::OK, [(header::CONTENT_TYPE, "text/html")]))
}
