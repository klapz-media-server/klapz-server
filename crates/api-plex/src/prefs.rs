//! Settings: the server's, which Plex clients are refused, and a library's.
//!
//! `/:/prefs` answers `403`. Plex Web draws its server settings screens — general, remote
//! access, agents, languages, optimized versions, Live TV, troubleshooting — only once that
//! list has loaded, and every one of them drives machinery this server does not have. Refused,
//! the screens are not offered at all; served, they open onto routes that fail. Nothing else
//! in Plex Web reads the list: the licence agreement it holds is only looked at once loaded.

use async_graphql::{Name, Value, Variables};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use klapz_api::library::LIBRARY_TYPE;
use klapz_api::GlobalId;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{AdminCaller, Caller};
use crate::client::ClientIdentity;
use crate::error::ApiError;
use crate::gql;
use crate::language::Language;
use crate::response::{PlexResponse, ResponseFormat};
use crate::translations::Catalog;
use crate::PlexState;

/// Adds the route onto the caller's router rather than returning one to merge: the path
/// opens with a literal colon, which only the router with Axum's legacy checks turned off
/// accepts, and `merge` would re-validate it under the default rules.
pub fn add_routes(router: Router<PlexState>) -> Router<PlexState> {
    router
        .route("/:/prefs", get(refuse_prefs).put(refuse_prefs))
        .route(
            "/library/sections/{sectionId}/prefs",
            get(section_prefs).put(change_section_prefs),
        )
}

/// Response to `GET /library/sections/{id}/prefs`.
#[derive(Debug, Serialize)]
pub struct PrefsContainer {
    pub size: u32,
    #[serde(rename = "Setting")]
    pub setting: Vec<Setting>,
}

/// One setting, in the reference's attribute order.
#[derive(Debug, Serialize)]
pub struct Setting {
    pub id: &'static str,
    pub label: &'static str,
    pub summary: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub default: String,
    pub value: String,
    pub hidden: bool,
    pub advanced: bool,
    pub group: &'static str,
    /// The choices of an enumerated setting, as `value:Label` pairs.
    #[serde(rename = "enumValues", skip_serializing_if = "Option::is_none")]
    pub enum_values: Option<String>,
}

/// `GET` and `PUT /:/prefs`, to any caller, an owner of the server included.
async fn refuse_prefs(_caller: Caller) -> ApiError {
    ApiError::Forbidden
}

const LIBRARY_SETTINGS_QUERY: &str = r#"
query PlexLibrarySettings($id: ID!) {
  node(id: $id) {
    ... on Library {
      kind
      settings(namespace: "markers") { edges { node { key value } } }
    }
  }
}
"#;

#[derive(Debug, Deserialize)]
struct LibrarySettingsData {
    node: Option<LibrarySettingsNode>,
}

#[derive(Debug, Deserialize)]
struct LibrarySettingsNode {
    kind: String,
    settings: Edges,
}

#[derive(Debug, Deserialize)]
struct Edges {
    edges: Vec<Edge>,
}

#[derive(Debug, Deserialize)]
struct Edge {
    node: StoredSetting,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSetting {
    key: String,
    value: String,
}

/// One of the reference's library settings for intro and credits detection, and the official
/// API's key for it.
struct DetectionPref {
    id: &'static str,
    key: &'static str,
    label: &'static str,
    summary: &'static str,
    /// Whether a film library has it: an intro is a series'.
    films_too: bool,
}

const DETECTION_PREFS: [DetectionPref; 2] = [
    DetectionPref {
        id: "enableIntroMarkerGeneration",
        key: "markers.intros.enabled",
        label: "Enable intro detection",
        summary: "Detect intros and allow intro skipping for items in this library when \
                  enabled in server settings.",
        films_too: false,
    },
    DetectionPref {
        id: "enableCreditsMarkerGeneration",
        key: "markers.credits.enabled",
        label: "Enable credits detection",
        summary: "Detect credits and allow credits skipping for items in this library when \
                  enabled in server settings.",
        films_too: true,
    },
];

/// `GET /library/sections/{id}/prefs`: a library's settings.
///
/// The reference lists 17 for a film library and 18 for a series, nearly all about scanning
/// and matching, which are out of scope here. As with the server's own, the two Plex Web
/// looks up by name are published at their defaults: no library is hidden, and nothing is
/// matched. Then intro detection for a series and credits detection, the official API's
/// `markers.intros.enabled` and `markers.credits.enabled`, under the reference's names and
/// labels, which its binary holds in English only. The rest of the dialog is drawn from
/// whatever the list holds.
async fn section_prefs(
    _caller: Caller,
    client: ClientIdentity,
    State(state): State<PlexState>,
    Path(section): Path<i64>,
    format: ResponseFormat,
) -> Result<PlexResponse<PrefsContainer>, ApiError> {
    let library = library_settings(&state, section).await?;
    let mut setting = section_settings(Language::of(&client).catalog());
    setting.extend(detection_settings(&library));
    Ok(PlexResponse::new(
        PrefsContainer {
            size: u32::try_from(setting.len()).unwrap_or(u32::MAX),
            setting,
        },
        format,
    ))
}

async fn library_settings(
    state: &PlexState,
    section: i64,
) -> Result<LibrarySettingsNode, ApiError> {
    let mut variables = Variables::default();
    variables.insert(
        Name::new("id"),
        Value::String(GlobalId::encode(LIBRARY_TYPE, section)),
    );
    let data: LibrarySettingsData =
        gql::execute(&state.schema, LIBRARY_SETTINGS_QUERY, variables).await?;
    data.node.ok_or(ApiError::NotFound)
}

/// The detection settings a library of this kind has. A caller who is not an owner of the
/// server is given no value, and sees the defaults.
fn detection_settings(library: &LibrarySettingsNode) -> Vec<Setting> {
    let has = |pref: &DetectionPref| match library.kind.as_str() {
        "SHOW" => true,
        "MOVIE" => pref.films_too,
        _ => false,
    };
    DETECTION_PREFS
        .iter()
        .filter(|pref| has(pref))
        .map(|pref| Setting {
            id: pref.id,
            label: pref.label,
            summary: pref.summary,
            kind: "bool",
            default: "true".to_owned(),
            value: library
                .settings
                .edges
                .iter()
                .find(|edge| edge.node.key == pref.key)
                .map_or_else(|| "true".to_owned(), |edge| edge.node.value.clone()),
            hidden: false,
            advanced: false,
            group: "",
            enum_values: None,
        })
        .collect()
}

const UPDATE_SETTINGS: &str = r"
mutation PlexUpdateLibrarySettings($input: UpdateLibrarySettingsInput!) {
  updateLibrarySettings(input: $input) { userErrors { code } }
}
";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateData {
    update_library_settings: Refusals,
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

/// `PUT /library/sections/{id}/prefs`, for the server's owners only; the others are told it does
/// not exist. The detection settings are changed, as `0`, `1`, `true` or `false`, and the two
/// published at their defaults may be sent at them; any other setting is one this server
/// cannot honor, and answers `501` with nothing changed.
async fn change_section_prefs(
    _caller: AdminCaller,
    State(state): State<PlexState>,
    Path(section): Path<i64>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<StatusCode, ApiError> {
    let mut settings = Vec::new();
    for (name, value) in &params {
        if name.starts_with("X-Plex-") {
            continue;
        }
        if let Some(DetectionPref { key, .. }) = DETECTION_PREFS.iter().find(|pref| pref.id == name)
        {
            let value = match value.as_str() {
                "1" | "true" => "true",
                "0" | "false" => "false",
                _ => return Err(ApiError::BadRequest),
            };
            settings.push(json!({ "key": key, "value": value }));
            continue;
        }
        let at_default = matches!(
            (name.as_str(), value.as_str()),
            ("hidden", "0") | ("includeAdultContent", "0" | "false")
        );
        if !at_default {
            return Err(ApiError::NotImplemented);
        }
    }
    let variables = Variables::from_json(json!({
        "input": {
            "libraryId": GlobalId::encode(LIBRARY_TYPE, section),
            "settings": settings,
        }
    }));
    let data: UpdateData = gql::execute(&state.schema, UPDATE_SETTINGS, variables).await?;
    match data.update_library_settings.user_errors.first() {
        None => Ok(StatusCode::OK),
        Some(error) if error.code == "LIBRARY_NOT_FOUND" => Err(ApiError::NotFound),
        Some(_) => Err(ApiError::BadRequest),
    }
}

/// Every default and value here is a string on the wire, even for a boolean.
fn section_settings(catalog: &'static Catalog) -> Vec<Setting> {
    let text = |value: &str| value.to_owned();
    vec![
        Setting {
            id: "hidden",
            label: catalog.visibility,
            summary: catalog.visibility_summary,
            kind: "int",
            default: text("0"),
            value: text("0"),
            hidden: false,
            advanced: false,
            group: "",
            enum_values: Some(format!(
                "0:{}|1:{}|2:{}",
                catalog.visibility_everywhere,
                catalog.visibility_no_home,
                catalog.visibility_nowhere
            )),
        },
        Setting {
            id: "includeAdultContent",
            label: catalog.adult_matching,
            summary: catalog.adult_matching_summary,
            kind: "bool",
            default: text("false"),
            value: text("false"),
            hidden: false,
            advanced: false,
            group: "",
            enum_values: None,
        },
    ]
}
