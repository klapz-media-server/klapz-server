//! Subtitles read apart from what plays their file: `/subtitles/{id}.{ext}?token=…`.
//!
//! `id` is a `MediaStream`'s global id and `ext` the format it is read in (`srt`, `vtt`,
//! `ass`, `ttml`): a track extracted by the subtitle engine (kept once extracted), a sidecar
//! converted, or a translation, extracted and translated the first time it is read and
//! followed as it is made. The caller is the request's, as everywhere: `token` in the query
//! carries its credential as segments carry theirs, so that a player can hand the address to
//! whatever draws the subtitle. Rights are the official API's (`subtitle_request`): a
//! subtitle the caller cannot read is not there.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use klapz_api::translation::{subtitle_request, SubtitleRefusal};
use klapz_api::ApiContext;
use klapz_core::language::{Language, LanguageTag};
use klapz_core::sidecar::subtitle_text;
use klapz_core::stream::{
    StreamTrack, SubtitleFormat, SubtitleMedia, SubtitleOrigin, SubtitleRequest,
};
use klapz_core::translation::CueFormat;
use klapz_core::Principal;
use klapz_transcoder::media::{read_sidecar, resolve_sidecar, resolve_within};
use klapz_transcoder::plan::Track;
use klapz_transcoder::subtitle::{self, SubtitleSource};
use klapz_transcoder::Transcoder;

use crate::translations::{self, TranslationFailure, Translations};

#[derive(Debug)]
pub struct SubtitleFiles {
    transcoder: Arc<Transcoder>,
    translations: Arc<Translations>,
}

impl SubtitleFiles {
    pub fn new(transcoder: Arc<Transcoder>, translations: Arc<Translations>) -> Self {
        Self {
            transcoder,
            translations,
        }
    }
}

/// Whether the format holds the subtitle: pictures only as TTML, text and translations in any
/// text format.
fn deliverable(request: &SubtitleRequest) -> bool {
    match &request.origin {
        SubtitleOrigin::Track(track) if track.translation.is_some() => {
            cue_format(request.format).is_some()
        }
        SubtitleOrigin::Track(track) => engine_format(request.format).holds(&track.codec),
        SubtitleOrigin::Sidecar(_) => request.format != SubtitleFormat::Ttml,
    }
}

pub(crate) const fn engine_format(format: SubtitleFormat) -> subtitle::SubtitleFormat {
    match format {
        SubtitleFormat::Ass => subtitle::SubtitleFormat::Ass,
        SubtitleFormat::WebVtt => subtitle::SubtitleFormat::WebVtt,
        SubtitleFormat::Srt => subtitle::SubtitleFormat::Srt,
        SubtitleFormat::Ttml => subtitle::SubtitleFormat::Ttml,
    }
}

/// The format a translation is written in, which holds no pictures.
pub(crate) const fn cue_format(format: SubtitleFormat) -> Option<CueFormat> {
    match format {
        SubtitleFormat::Ass => Some(CueFormat::Ass),
        SubtitleFormat::WebVtt => Some(CueFormat::WebVtt),
        SubtitleFormat::Srt => Some(CueFormat::Srt),
        SubtitleFormat::Ttml => None,
    }
}

/// The format an address's extension names.
fn format_of(extension: &str) -> Option<SubtitleFormat> {
    match extension.to_ascii_lowercase().as_str() {
        "srt" => Some(SubtitleFormat::Srt),
        "vtt" => Some(SubtitleFormat::WebVtt),
        "ass" | "ssa" => Some(SubtitleFormat::Ass),
        "ttml" => Some(SubtitleFormat::Ttml),
        _ => None,
    }
}

/// A subtitle as the transcoder addresses it.
pub(crate) fn engine_track(track: &StreamTrack) -> Track {
    Track {
        index: track.position,
        codec: track.codec.clone(),
        language: track.language.map(|tag| tag.to_string()),
        language_code: track
            .language
            .map(LanguageTag::language)
            .filter(|language| language.is_language())
            .and_then(Language::terminological_code)
            .map(ToOwned::to_owned),
        teletext_page: track.teletext_page,
        file: None,
    }
}

/// A subtitle's text, typed as its format: never as a page of this origin, since its markup
/// would run with the viewer's session.
pub(crate) fn subtitle_response(format: SubtitleFormat, body: Body) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                format!("{}; charset=utf-8", engine_format(format).mime_type()),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        body,
    )
        .into_response()
}

/// A translation's body, or why there is none.
pub(crate) async fn translation_body(
    translations: &Translations,
    media: &SubtitleMedia,
    track: &StreamTrack,
    format: SubtitleFormat,
) -> Result<Body, StatusCode> {
    let (Some(order), Some(cues)) = (track.translation.as_deref(), cue_format(format)) else {
        return Err(StatusCode::NOT_FOUND);
    };
    match translations.open(media, order).await {
        Ok(translated) => Ok(translations::body(translated, cues)),
        Err(TranslationFailure::Translation(error)) => {
            tracing::info!(%error, "a translation was asked for while none can be made");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
        Err(error) => {
            tracing::warn!(%error, "a translation could not be opened");
            Err(StatusCode::NOT_FOUND)
        }
    }
}

#[derive(Debug, Clone)]
struct Reading {
    files: Arc<SubtitleFiles>,
    api: ApiContext,
}

pub fn router(files: Arc<SubtitleFiles>, api: ApiContext) -> Router {
    Router::new()
        .route("/subtitles/{name}", get(read))
        .with_state(Reading { files, api })
}

/// `GET /subtitles/{id}.{ext}`: the subtitle `id`, in the format `ext` names.
async fn read(
    State(reading): State<Reading>,
    Path(name): Path<String>,
    caller: Option<Extension<Principal>>,
) -> Response {
    let Some(Extension(caller)) = caller else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some((id, format)) = name
        .rsplit_once('.')
        .and_then(|(id, extension)| Some((id, format_of(extension)?)))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let request = match subtitle_request(&reading.api, &caller, id, format).await {
        Ok(request) => request,
        Err(SubtitleRefusal::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::warn!(%error, "a subtitle could not be looked up");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if !deliverable(&request) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match content(&reading.files, &request).await {
        Ok(body) => subtitle_response(request.format, body),
        Err(status) => status.into_response(),
    }
}

async fn content(files: &SubtitleFiles, request: &SubtitleRequest) -> Result<Body, StatusCode> {
    let media = &request.media;
    match &request.origin {
        SubtitleOrigin::Track(track) if track.translation.is_some() => {
            translation_body(&files.translations, media, track, request.format).await
        }
        SubtitleOrigin::Track(track) => {
            let path = resolve_within(&media.path, &media.roots)
                .await
                .map_err(|_| StatusCode::NOT_FOUND)?;
            let source = SubtitleSource {
                path,
                content_hash: media.content_hash.clone(),
            };
            files
                .transcoder
                .extract_subtitle(&source, engine_track(track), engine_format(request.format))
                .await
                .map(Body::from)
                .map_err(|error| {
                    tracing::warn!(%error, "a subtitle could not be extracted");
                    StatusCode::NOT_FOUND
                })
        }
        SubtitleOrigin::Sidecar(sidecar) => {
            let file = resolve_sidecar(&sidecar.path, &sidecar.media_path, &sidecar.roots)
                .await
                .map_err(|_| StatusCode::NOT_FOUND)?;
            let codec = crate::translations::sidecar_codec(&file);
            if engine_format(request.format).extension() == file_extension(&file) {
                let bytes = read_sidecar(&file)
                    .await
                    .map_err(|_| StatusCode::NOT_FOUND)?;
                return Ok(Body::from(Bytes::from(subtitle_text(bytes))));
            }
            let source = SubtitleSource {
                path: file,
                content_hash: None,
            };
            let track = Track {
                index: 0,
                codec: codec.to_owned(),
                language: None,
                language_code: None,
                teletext_page: None,
                file: None,
            };
            files
                .transcoder
                .extract_subtitle(&source, track, engine_format(request.format))
                .await
                .map(Body::from)
                .map_err(|_| StatusCode::NOT_FOUND)
        }
    }
}

fn file_extension(file: &std::path::Path) -> String {
    file.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_names_its_format_by_its_extension() {
        assert_eq!(format_of("srt"), Some(SubtitleFormat::Srt));
        assert_eq!(format_of("VTT"), Some(SubtitleFormat::WebVtt));
        assert_eq!(format_of("ssa"), Some(SubtitleFormat::Ass));
        assert_eq!(format_of("ttml"), Some(SubtitleFormat::Ttml));
        assert_eq!(format_of("pgs"), None);
    }
}
