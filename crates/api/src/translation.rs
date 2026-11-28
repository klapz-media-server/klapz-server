//! Subtitles a language model translates, on the official API.
//!
//! Each file lists its translated tracks among its own while an owner keeps translation set up
//! (`core::translation`), as `MediaStream`s with a `translation`; a track is read apart with
//! `/subtitles/{id}.{ext}` (`subtitle_request`), burned in or served beside a stream with
//! `startStream`, like any other.

use std::sync::Arc;

use async_graphql::{Context, Object, Result};
use klapz_core::metadata::{MediaStream, MetadataError, StreamKind};
use klapz_core::settings::{self, SettingsCipher, SettingsRepository};
use klapz_core::stream::{
    StreamTrack, SubtitleFormat, SubtitleMedia, SubtitleOrigin, SubtitleRequest, TranslationOrder,
};
use klapz_core::translation::{self, TranslationLanguage};
use klapz_core::{MediaFile, MetadataItem, PartId, Principal, StreamId};

use crate::media::Track;
use crate::node::GlobalId;
use crate::schema::ApiContext;

/// The languages files are translated into now: none when translation is off or its settings
/// cannot be read, which hides the tracks rather than failing what lists them.
pub(crate) async fn languages(
    settings: &dyn SettingsRepository,
    cipher: Option<&SettingsCipher>,
) -> Vec<&'static TranslationLanguage> {
    match translation::config(settings, cipher).await {
        Ok(config) => config.map(|config| config.languages).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "settings unreadable: no subtitle is offered translated");
            Vec::new()
        }
    }
}

/// The tracks of `files`, each file's translations after its own.
pub(crate) async fn tracks_of(
    api: &ApiContext,
    files: &[PartId],
) -> std::result::Result<Vec<MediaStream>, MetadataError> {
    let stored = api.metadata.streams_for(files).await?;
    let languages = languages(api.settings.as_ref(), api.settings_cipher.as_deref()).await;
    Ok(translation::with_translations(stored, &languages))
}

/// A track by its id: stored, or a translation still offered.
pub(crate) async fn track(
    api: &ApiContext,
    id: StreamId,
) -> std::result::Result<Option<MediaStream>, MetadataError> {
    let Some((file, _)) = translation::translated_track(id) else {
        return api.metadata.stream(id).await;
    };
    Ok(tracks_of(api, &[file])
        .await?
        .into_iter()
        .find(|stream| stream.id == id))
}

/// What the model is told the work is: `Title (2010)`.
pub(crate) fn work_of(item: &MetadataItem) -> Option<String> {
    let title = item.title.as_deref()?;
    Some(match item.year {
        Some(year) => format!("{title} ({year})"),
        None => title.to_owned(),
    })
}

/// A subtitle as the engine is asked for it: a track of the file, a sidecar beside it, or a
/// translation of one of those.
pub(crate) fn stream_track(
    stream: &MediaStream,
    streams: &[MediaStream],
    file: &MediaFile,
    roots: &[String],
    work: Option<&str>,
) -> StreamTrack {
    let mut track = StreamTrack::of(stream);
    track.translation = translation_order(stream, streams, file, roots, work).map(Box::new);
    track
}

fn translation_order(
    stream: &MediaStream,
    streams: &[MediaStream],
    file: &MediaFile,
    roots: &[String],
    work: Option<&str>,
) -> Option<TranslationOrder> {
    let translated = stream.translation?;
    let source = streams
        .iter()
        .find(|candidate| candidate.id == translated.source)?;
    let (origin, key) = match origin(source, file, roots) {
        SubtitleOrigin::Track(track) => {
            let key = match track.teletext_page {
                Some(page) => format!("{}-p{page}", track.position),
                None => track.position.to_string(),
            };
            (SubtitleOrigin::Track(track), key)
        }
        // A sidecar has no index: its track's id names it.
        sidecar @ SubtitleOrigin::Sidecar(_) => (sidecar, format!("sidecar-{}", source.id)),
    };
    Some(TranslationOrder {
        source: origin,
        source_key: key,
        from: translation::source_language(source),
        to: translated.language,
        work: work.map(str::to_owned),
    })
}

/// Where a stored subtitle's text is read: the media file, or its sidecar.
fn origin(stream: &MediaStream, file: &MediaFile, roots: &[String]) -> SubtitleOrigin {
    match klapz_core::sidecar::Sidecar::of(stream) {
        Some(klapz_core::sidecar::Sidecar::File(path)) => {
            SubtitleOrigin::Sidecar(klapz_core::sidecar::SidecarSource {
                path,
                media_path: file.path.clone(),
                roots: roots.to_vec(),
            })
        }
        _ => SubtitleOrigin::Track(StreamTrack::of(stream)),
    }
}

/// How a subtitle is translated.
#[derive(Debug, Clone, Copy)]
pub struct SubtitleTranslation(pub klapz_core::translation::Translation);

#[Object]
impl SubtitleTranslation {
    /// The language it is translated into, ISO 639-1: `fr`.
    async fn language(&self) -> &'static str {
        self.0.language.code
    }

    /// The language's name in English: `French`.
    async fn language_name(&self) -> &'static str {
        self.0.language.name
    }

    /// The subtitle of the same file it is translated from.
    async fn source(&self, context: &Context<'_>) -> Result<Option<Track>> {
        let api = context.data::<ApiContext>()?;
        Ok(api.metadata.stream(self.0.source).await?.map(Track))
    }
}

/// Why a subtitle cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum SubtitleRefusal {
    /// No such subtitle, or none the caller can read.
    #[error("no such subtitle")]
    NotFound,
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    #[error(transparent)]
    Library(#[from] klapz_core::library::LibraryError),
}

/// The subtitle `track` (a `MediaStream`'s global id) as the media engine reads it, for
/// `caller`: what `/subtitles/{id}.{ext}` serves. Not a resolver, since what it answers holds
/// paths, but held to the schema's rights: a track of a library the caller cannot read is not
/// there.
///
/// # Errors
///
/// [`SubtitleRefusal::NotFound`] for anything but a subtitle of a file the caller reads, or a
/// translation whose source is gone; storage failures otherwise.
pub async fn subtitle_request(
    api: &ApiContext,
    caller: &Principal,
    track: &str,
    format: SubtitleFormat,
) -> std::result::Result<SubtitleRequest, SubtitleRefusal> {
    let id = GlobalId::decode(track)
        .ok()
        .filter(|decoded| decoded.type_name == crate::media::STREAM_TYPE)
        .map(|decoded| StreamId::new(decoded.key))
        .ok_or(SubtitleRefusal::NotFound)?;
    let stream = self::track(api, id)
        .await?
        .filter(|stream| stream.kind == StreamKind::Subtitle)
        .ok_or(SubtitleRefusal::NotFound)?;
    let file = api
        .metadata
        .file(stream.file_id)
        .await?
        .ok_or(SubtitleRefusal::NotFound)?;
    let version = api
        .metadata
        .version(file.version_id)
        .await?
        .ok_or(SubtitleRefusal::NotFound)?;
    let item = match api.metadata.item(version.item_id).await {
        Ok(item) => item,
        Err(MetadataError::ItemNotFound(_)) => return Err(SubtitleRefusal::NotFound),
        Err(error) => return Err(error.into()),
    };
    if caller.libraries.role(item.section_id).is_none() {
        return Err(SubtitleRefusal::NotFound);
    }
    let roots: Vec<String> = api
        .library
        .roots_for(&[item.section_id])
        .await?
        .into_iter()
        .map(|root| root.path)
        .collect();
    let origin = if stream.translation.is_some() {
        let streams = tracks_of(api, &[file.id]).await?;
        let track = stream_track(&stream, &streams, &file, &roots, work_of(&item).as_deref());
        if track.translation.is_none() {
            // Its source is no longer among the file's subtitles.
            return Err(SubtitleRefusal::NotFound);
        }
        SubtitleOrigin::Track(track)
    } else {
        origin(&stream, &file, &roots)
    };
    Ok(SubtitleRequest {
        media: SubtitleMedia {
            path: file.path,
            roots,
            content_hash: file.content_hash,
        },
        origin,
        format,
    })
}

/// `subtitleTranslationModels`: what a provider offers, for an owner choosing one.
pub(crate) async fn models(context: &Context<'_>, provider: &str) -> Result<Vec<String>> {
    crate::access::require_owner(context)?;
    let api = context.data::<ApiContext>()?;
    let Some(translator) = api.translator.as_ref().map(Arc::clone) else {
        return Ok(Vec::new());
    };
    // The key and the address set, whether translation is on or not: an owner chooses a model
    // before switching it on.
    let repository = api.settings.as_ref();
    let set = settings::value_of(repository, &settings::TRANSLATION_PROVIDER).await?;
    let config = if set == provider {
        let endpoint = settings::value_of(repository, &settings::TRANSLATION_ENDPOINT).await?;
        Some(translation::TranslationConfig {
            languages: Vec::new(),
            provider: set,
            model: settings::value_of(repository, &settings::TRANSLATION_MODEL).await?,
            api_key: settings::secret_of(
                repository,
                api.settings_cipher.as_deref(),
                &settings::TRANSLATION_API_KEY,
            )
            .await?
            .unwrap_or_default(),
            endpoint: (!endpoint.is_empty()).then_some(endpoint),
        })
    } else {
        None
    };
    translator
        .models(provider, config.as_ref())
        .await
        .map_err(|error| async_graphql::Error::new(error.to_string()))
}
