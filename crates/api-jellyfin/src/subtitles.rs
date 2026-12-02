//! Subtitles delivered beside what plays: `DeliveryMethod: External` on every text subtitle
//! `PlaybackInfo` lists, and `/Videos/{id}/{mediaSourceId}/Subtitles/{index}[/{ticks}]/Stream.{format}`,
//! which finds the track on the official API and sends the player to the server's own
//! `/subtitles/{id}.{ext}`, the request's token as its `token`: a track extracted, a sidecar
//! converted, or a language model's translation, whose lines come as they are made.
//!
//! The track is named by its `Index`, a position in the file, as every Jellyfin route names it.
//! A start position is accepted and ignored: the subtitle is the whole file's, on the media's
//! timeline, which is the timeline this server's conversions keep.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::JellyfinError;
use crate::playback::{file_of, playable_item, track_at};
use crate::JellyfinState;

pub fn router() -> Router<JellyfinState> {
    Router::new()
        .route(
            "/videos/{id}/{source}/subtitles/{index}/{name}",
            get(subtitle_stream),
        )
        .route(
            "/videos/{id}/{source}/subtitles/{index}/{ticks}/{name}",
            get(subtitle_stream_from),
        )
}

/// The formats a player reads a subtitle apart in, as a device profile names them, ours first.
fn format_of(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "vtt" | "webvtt" => Some("WEBVTT"),
        "srt" | "subrip" => Some("SRT"),
        "ass" | "ssa" => Some("ASS"),
        _ => None,
    }
}

/// The extension a format's address takes.
fn extension_of(format: &str) -> &'static str {
    match format {
        "SRT" => "srt",
        "ASS" => "ass",
        _ => "vtt",
    }
}

/// The text format a player asks its external subtitles in: the first of its profile's
/// `External` ones this server writes, else `WebVTT`, which every browser draws.
pub(crate) fn delivered_format(profiles: &[SubtitleProfile]) -> &'static str {
    profiles
        .iter()
        .filter(|profile| {
            profile
                .method
                .as_deref()
                .is_some_and(|method| method.eq_ignore_ascii_case("external"))
        })
        .find_map(|profile| profile.format.as_deref().and_then(format_of))
        .unwrap_or("WEBVTT")
}

/// One of a device profile's `SubtitleProfiles`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct SubtitleProfile {
    format: Option<String>,
    method: Option<String>,
}

/// Marks every text subtitle of a media source as delivered apart, at its address. Pictures
/// stay as they are: a player burns them in through a conversion.
pub(crate) fn deliver(
    source: &mut Value,
    item: &str,
    source_id: &str,
    token: &str,
    format: &'static str,
) {
    let Some(streams) = source.get_mut("MediaStreams").and_then(Value::as_array_mut) else {
        return;
    };
    for stream in streams.iter_mut().filter_map(Value::as_object_mut) {
        let is_text = stream.get("Type").and_then(Value::as_str) == Some("Subtitle")
            && stream.get("IsTextSubtitleStream").and_then(Value::as_bool) == Some(true);
        let Some(index) = stream
            .get("Index")
            .and_then(Value::as_i64)
            .filter(|_| is_text)
        else {
            continue;
        };
        put_delivery(stream, &delivery_url(item, source_id, index, token, format));
    }
}

fn put_delivery(stream: &mut Map<String, Value>, url: &str) {
    stream.insert("DeliveryMethod".to_owned(), json!("External"));
    stream.insert("DeliveryUrl".to_owned(), json!(url));
    stream.insert("IsExternalUrl".to_owned(), json!(false));
}

/// Relative to the server's base, as the reference writes it.
fn delivery_url(item: &str, source: &str, index: i64, token: &str, format: &str) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("ApiKey", token);
    format!(
        "/Videos/{item}/{source}/Subtitles/{index}/0/Stream.{}?{}",
        extension_of(format),
        query.finish()
    )
}

async fn subtitle_stream(
    State(state): State<JellyfinState>,
    Path((item, source, index, name)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, JellyfinError> {
    let token = crate::auth::token(&headers, uri.query());
    open(&state, &item, &source, &index, &name, token.as_deref()).await
}

async fn subtitle_stream_from(
    State(state): State<JellyfinState>,
    Path((item, source, index, _ticks, name)): Path<(String, String, String, String, String)>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, JellyfinError> {
    let token = crate::auth::token(&headers, uri.query());
    open(&state, &item, &source, &index, &name, token.as_deref()).await
}

async fn open(
    state: &JellyfinState,
    item: &str,
    source: &str,
    index: &str,
    name: &str,
    token: Option<&str>,
) -> Result<Response, JellyfinError> {
    let format = name
        .strip_prefix("stream.")
        .and_then(format_of)
        .ok_or(JellyfinError::NotFound)?;
    let index: i32 = index.parse().map_err(|_| JellyfinError::NotFound)?;
    let item = playable_item(state, item).await?;
    let file = file_of(&item, Some(source))?;
    let track = track_at(&file.streams, Some(index), "SUBTITLE").ok_or(JellyfinError::NotFound)?;
    let mut address = format!("/subtitles/{}.{}", track.id, extension_of(format));
    if let Some(token) = token {
        address.push_str("?token=");
        address.extend(form_urlencoded::byte_serialize(token.as_bytes()));
    }
    Ok(Redirect::temporary(&address).into_response())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn every_text_subtitle_is_delivered_apart_and_pictures_stay() {
        let mut source = json!({ "MediaStreams": [
            { "Type": "Video", "Index": 0 },
            { "Type": "Subtitle", "Index": 3, "IsTextSubtitleStream": true },
            { "Type": "Subtitle", "Index": 4, "IsTextSubtitleStream": false },
        ]});
        deliver(&mut source, "abc", "def", "tok en", "WEBVTT");
        let streams = source["MediaStreams"].as_array().unwrap();
        assert_eq!(streams[1]["DeliveryMethod"], "External");
        assert_eq!(
            streams[1]["DeliveryUrl"],
            "/Videos/abc/def/Subtitles/3/0/Stream.vtt?ApiKey=tok+en"
        );
        assert!(streams[0].get("DeliveryMethod").is_none());
        assert!(streams[2].get("DeliveryMethod").is_none());
    }

    #[test]
    fn a_player_gets_the_first_external_format_it_names_that_is_written_here() {
        let profile = |format: &str, method: &str| SubtitleProfile {
            format: Some(format.to_owned()),
            method: Some(method.to_owned()),
        };
        assert_eq!(delivered_format(&[]), "WEBVTT");
        assert_eq!(
            delivered_format(&[
                profile("pgssub", "External"),
                profile("vtt", "Encode"),
                profile("ass", "External"),
            ]),
            "ASS"
        );
    }
}
