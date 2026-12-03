//! The server's background work as Plex clients see it: `GET /activities`, cancelling one, and
//! the notification socket that announces each as it starts and ends.
//!
//! Plex Web fetches `/activities` once its notification socket is open, then follows the
//! socket's `activity` notifications to draw its activity menu. Both come from the official
//! API's `activities`: a file's headers read, its packets measured, its subtitles extracted,
//! its seeking thumbnails made, a film or a series matched.
//!
//! Plex Web shows an activity only when it knows its `type`, from a fixed list. Each kind is
//! published under the type the reference gives the same work, with the title its binary
//! names it by; Plex has no activity for extracting subtitles, so ours is published as its
//! subtitle download, the one subtitle type on that list (`docs/plex/spec-gaps.md`).

use std::collections::HashMap;
use std::time::Duration;

use async_graphql::Variables;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use klapz_api::in_process::{self, RequestOrigin};
use klapz_api::{ApiSchema, GlobalId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Caller;
use crate::error::ApiError;
use crate::gql;
use crate::response::{PlexResponse, ResponseFormat};
use crate::PlexState;

pub fn router() -> Router<PlexState> {
    Router::new()
        .route("/activities", get(activities))
        .route("/activities/{activityId}", axum::routing::delete(cancel))
}

/// The notification socket, at the spec's address and at Plex Web's, which differ by an `s`.
pub fn add_routes(router: Router<PlexState>) -> Router<PlexState> {
    router
        .route("/:/websocket/notifications", get(notifications))
        .route("/:/websockets/notifications", get(notifications))
}

/// How often the socket looks for activities started or ended since. Reading the headers of
/// a file takes a fraction of a second, so the briefest are never announced; the menu is for
/// what lasts.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How long a socket stays open. It holds the caller as it was when it opened, so a user shut
/// out since would go on being told; Plex Web opens a new one, which authenticates again.
const SOCKET_LIFETIME: Duration = Duration::from_secs(300);

const ACTIVITIES_QUERY: &str = r"
query PlexActivities {
  activities(first: 500) {
    edges {
      node {
        id
        kind
        item {
          __typename
          title
          ... on Episode { number season { number } show { title } }
        }
      }
    }
  }
}
";

#[derive(Debug, Deserialize)]
struct ActivitiesData {
    activities: GqlConnection,
}

#[derive(Debug, Deserialize)]
struct GqlConnection {
    edges: Vec<GqlEdge>,
}

#[derive(Debug, Deserialize)]
struct GqlEdge {
    node: GqlActivity,
}

#[derive(Debug, Deserialize)]
struct GqlActivity {
    id: String,
    kind: String,
    item: Option<GqlItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlItem {
    #[serde(rename = "__typename")]
    typename: String,
    title: Option<String>,
    number: Option<i32>,
    season: Option<GqlNumbered>,
    show: Option<GqlTitled>,
}

#[derive(Debug, Deserialize)]
struct GqlNumbered {
    number: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct GqlTitled {
    title: Option<String>,
}

/// `Activity`, in the spec's attribute order.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlexActivity {
    /// The activity's number on the official API. Plex's own are UUIDs; clients only compare
    /// them.
    pub uuid: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// The work stops when it is done: stopping it earlier would leave it queued, to start
    /// again at once.
    pub cancellable: bool,
    /// The owner of the server the caller sees, as `accountID` is in its history.
    #[serde(rename = "userID")]
    pub user_id: u32,
    pub title: &'static str,
    /// What is worked on, as the spec's example names an episode: `Firefly S01 E05`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// `-1`, which the spec reads as indeterminate: none of this work reports how far it is.
    pub progress: i32,
}

/// Response to `GET /activities`: `<MediaContainer size="0">` and nothing inside when idle, as
/// the reference sends it.
#[derive(Debug, Serialize)]
pub struct ActivitiesContainer {
    pub size: usize,
    #[serde(rename = "Activity", skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<PlexActivity>,
}

async fn activities(
    _caller: Caller,
    State(state): State<PlexState>,
    format: ResponseFormat,
) -> Result<PlexResponse<ActivitiesContainer>, ApiError> {
    let activities = under_way(&state.schema).await?;
    Ok(PlexResponse::new(
        ActivitiesContainer {
            size: activities.len(),
            activities,
        },
        format,
    ))
}

/// `DELETE /activities/{activityId}`: `404` for an activity the caller cannot see, `400` for
/// the others, none of which can be cancelled, as the spec answers for one that cannot.
async fn cancel(
    _caller: Caller,
    State(state): State<PlexState>,
    Path(uuid): Path<String>,
) -> ApiError {
    match under_way(&state.schema).await {
        Ok(activities) if activities.iter().any(|activity| activity.uuid == uuid) => {
            ApiError::BadRequest
        }
        Ok(_) => ApiError::NotFound,
        Err(error) => error,
    }
}

async fn under_way(schema: &ApiSchema) -> Result<Vec<PlexActivity>, ApiError> {
    let data: ActivitiesData = gql::execute(schema, ACTIVITIES_QUERY, Variables::default()).await?;
    data.activities
        .edges
        .into_iter()
        .map(|edge| PlexActivity::from_graphql(edge.node))
        .collect()
}

impl PlexActivity {
    fn from_graphql(activity: GqlActivity) -> Result<Self, ApiError> {
        let id =
            GlobalId::decode(&activity.id).map_err(|error| ApiError::Internal(Box::new(error)))?;
        let (kind, title) = match activity.kind.as_str() {
            "MEDIA_ANALYSIS" => ("library.update.item.metadata", "Analyzing Media"),
            "DEEP_ANALYSIS" => ("library.update.item.metadata", "Deep Analysis"),
            "SUBTITLE_EXTRACTION" => ("subtitle.download", "Extracting Subtitles"),
            "METADATA_MATCHING" => ("library.update.item.metadata", "Updating Metadata"),
            _ => ("media.generate.bif", "Generating video preview thumbnails"),
        };
        Ok(Self {
            uuid: id.key.to_string(),
            kind,
            cancellable: false,
            user_id: 1,
            title,
            subtitle: activity.item.and_then(GqlItem::display_name),
            progress: -1,
        })
    }
}

impl GqlItem {
    fn display_name(self) -> Option<String> {
        let title = self.title?;
        if self.typename != "Episode" {
            return Some(title);
        }
        let show = self.show.and_then(|show| show.title);
        let season = self.season.and_then(|season| season.number);
        Some(match (show, season, self.number) {
            (Some(show), Some(season), Some(episode)) => {
                format!("{show} S{season:02} E{episode:02}")
            }
            _ => title,
        })
    }
}

/// Opens the socket. A plain `GET` answers `404`, as the reference's does.
async fn notifications(
    _caller: Caller,
    State(state): State<PlexState>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return ApiError::NotFound.into_response();
    };
    // The socket outlives the request, and with it the scope its queries run in: it takes the
    // caller along.
    let origin = RequestOrigin {
        caller: in_process::caller(),
        published: in_process::published(),
    };
    upgrade.on_upgrade(move |socket| in_process::scope(origin, announce(socket, state.schema)))
}

/// Tells the socket of each activity as it starts and as it ends, until the client goes, the
/// socket's lifetime runs out, or the activities cannot be read.
async fn announce(mut socket: WebSocket, schema: ApiSchema) {
    let mut known: HashMap<String, PlexActivity> = HashMap::new();
    let mut poll = tokio::time::interval(POLL_INTERVAL);
    let closing = tokio::time::sleep(SOCKET_LIFETIME);
    tokio::pin!(closing);
    loop {
        tokio::select! {
            () = &mut closing => break,
            received = socket.recv() => match received {
                // Pings are answered by the socket itself; nothing a client sends asks
                // anything of the server.
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            _ = poll.tick() => {
                let Ok(current) = under_way(&schema).await else {
                    break;
                };
                for message in changes(&mut known, current) {
                    if socket.send(Message::Text(message.into())).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

/// The notifications that bring `known` to `current`, ends first, and `known` brought there.
fn changes(known: &mut HashMap<String, PlexActivity>, current: Vec<PlexActivity>) -> Vec<String> {
    let mut messages = Vec::new();
    let ended: Vec<String> = known
        .keys()
        .filter(|uuid| !current.iter().any(|activity| &activity.uuid == *uuid))
        .cloned()
        .collect();
    for uuid in ended {
        if let Some(activity) = known.remove(&uuid) {
            messages.push(notification("ended", &activity));
        }
    }
    for activity in current {
        if !known.contains_key(&activity.uuid) {
            messages.push(notification("started", &activity));
            known.insert(activity.uuid.clone(), activity);
        }
    }
    messages
}

/// One `activity` notification, as Plex Web reads it from `NotificationContainer`.
fn notification(event: &str, activity: &PlexActivity) -> String {
    json!({
        "NotificationContainer": {
            "type": "activity",
            "size": 1,
            "ActivityNotification": [{
                "event": event,
                "uuid": activity.uuid,
                "Activity": activity,
            }],
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn activity(uuid: &str, title: &'static str) -> PlexActivity {
        PlexActivity {
            uuid: uuid.to_owned(),
            kind: "media.generate.bif",
            cancellable: false,
            user_id: 1,
            title,
            subtitle: Some("Soul".to_owned()),
            progress: -1,
        }
    }

    #[test]
    fn announces_what_started_and_what_ended_once() {
        let mut known = HashMap::new();
        let started = changes(&mut known, vec![activity("3", "a"), activity("4", "b")]);
        assert_eq!(started.len(), 2);
        assert!(changes(&mut known, vec![activity("3", "a"), activity("4", "b")]).is_empty());

        let next = changes(&mut known, vec![activity("4", "b"), activity("5", "c")]);
        let next: Vec<serde_json::Value> = next
            .iter()
            .map(|message| serde_json::from_str(message).unwrap())
            .collect();
        let event = |message: &serde_json::Value| {
            let notification = &message["NotificationContainer"]["ActivityNotification"][0];
            (
                notification["event"].as_str().unwrap().to_owned(),
                notification["Activity"]["uuid"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        };
        assert_eq!(
            next.iter().map(event).collect::<Vec<_>>(),
            [
                ("ended".to_owned(), "3".to_owned()),
                ("started".to_owned(), "5".to_owned())
            ]
        );
        assert_eq!(next[0]["NotificationContainer"]["type"], "activity");
    }

    #[test]
    fn names_an_episode_by_its_series_and_numbers() {
        let episode = GqlItem {
            typename: "Episode".to_owned(),
            title: Some("Out of Gas".to_owned()),
            number: Some(5),
            season: Some(GqlNumbered { number: Some(1) }),
            show: Some(GqlTitled {
                title: Some("Firefly".to_owned()),
            }),
        };
        assert_eq!(episode.display_name().as_deref(), Some("Firefly S01 E05"));
    }
}
