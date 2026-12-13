//! Streams at addresses of their own: `/streams/{id}/…?token=…`.
//!
//! The engine behind `startStream`, over the transcoder, and the routes a player reads a
//! stream from. Those routes take no account token. Each stream has an id and a secret of its
//! own, handed out once by the mutation, and a wrong secret answers as if the stream did not
//! exist. Every URL in a manifest carries the secret, because a relative reference would drop
//! the query, and every one is an absolute path, so that it resolves the same whether or not
//! the player followed a redirect to the manifest.
//!
//! A stream lives as long as its playback session, and reading it is a sign of life for that
//! session: at most every `TOUCH_INTERVAL`, a read pushes the session's expiry forward, and a
//! read whose session has gone stops the stream there and then.
//!
//! A stream's renditions are numbered from 0, the best: one, unless the player chooses its
//! quality. `/streams/{id}/{rendition}/…` holds a rendition's HLS playlist and segments, or its
//! DASH video; `/streams/{id}/audio/…` the DASH audio every rendition shares;
//! `/streams/{id}/subtitles.{vtt,ass,srt,ttml}` the subtitle asked for, whole, and
//! `/streams/{id}/subtitles/{position}.{vtt,ass,srt,ttml}` any track of the file the player can
//! switch to; `/streams/{id}/chapters.json` the chapters an HLS stream signals as Apple does.
//!
//! A conversion's manifests announce the work's intros, credits and advertisements on the
//! media's timeline, under the scheme [`MARKER_SCHEME`]: an `EventStream` per kind in DASH, an
//! `EXT-X-DATERANGE` per marker in each HLS rendition, dated from a program time of the Unix
//! epoch at the media's start.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt as _;
use klapz_core::lifecycle::{Lifecycle, SessionLocks};
use klapz_core::marker::{Marker, MarkerKind};
use klapz_core::playback::{PlaybackOutput, PlaybackRepository, StreamDecision};
use klapz_core::settings::{self, SettingsRepository};
use klapz_core::sidecar::{SidecarError, SidecarSource};
use klapz_core::stream::SubtitleFormat as PlayerSubtitleFormat;
use klapz_core::stream::{
    Delivery, DolbyVisionSignal, DynamicRange, FallbackRefusal, StartedStream, StreamChapter,
    StreamEngine, StreamError, StreamOrder, StreamProtocol, StreamQuality, StreamTrack,
    SubtitleFile, SubtitleMedia, SubtitleOutput,
};
use klapz_transcoder::adapt;
use klapz_transcoder::media::{read_sidecar, resolve_sidecar, resolve_within};
use klapz_transcoder::plan::{
    plan_ladder, Adaptation, AudioAction, CopyCodecs, Crf, H264Preset, H264Tuning, Ladder, Limits,
    StreamPlan, StreamSource, Track, VideoAction,
};
use klapz_transcoder::session::{DashTrack, Output, Protocol, StreamRequest, SubtitleDelivery};
use klapz_transcoder::subtitle::SubtitleFormat;
use klapz_transcoder::tone_map::{self, Curve, OutputRange, ToneMapDecision, ToneMapping};
use klapz_transcoder::{TranscodeError, Transcoder};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use tokio::io::AsyncReadExt as _;
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

use crate::subtitle_files::{subtitle_response, translation_body, SubtitleFiles};
use crate::translations::Translations;

/// How often reading a stream counts as a sign of life for its session. A player reads a
/// segment every few seconds; one write to the sessions per segment would be for nothing.
const TOUCH_INTERVAL: Duration = Duration::from_secs(30);

/// Streams kept at once. Each start makes one, and a client calling in a loop must not grow
/// the table without end: past this the least recently read goes.
const MAX_STREAMS: usize = 1000;

/// The codecs an encode is announced with before the process has written anything, as the
/// reference announces them.
const ENCODED_VIDEO_CODECS: &str = "avc1.640028";

#[derive(Debug)]
pub struct Streams {
    transcoder: Arc<Transcoder>,
    /// Read at every start, so that an owner's change applies from the next stream.
    settings: Arc<dyn SettingsRepository>,
    translations: Arc<Translations>,
    subtitle_files: Arc<SubtitleFiles>,
    entries: Mutex<HashMap<String, Entry>>,
}

#[derive(Debug)]
struct Entry {
    /// The transcoder session, for a conversion; the stored name of the playback otherwise.
    key: String,
    token: String,
    content: Content,
    read_at: Instant,
    /// When a read last counted as a sign of life for the session.
    touched_at: Instant,
}

#[derive(Debug, Clone)]
enum Content {
    File(PathBuf),
    Converted(Arc<Conversion>),
}

/// What a manifest announces of a conversion.
#[derive(Debug)]
struct Conversion {
    protocol: Protocol,
    ladder: Ladder,
    /// One per rendition, best first.
    pictures: Vec<Picture>,
    audio_bandwidth: i64,
    duration_ms: i64,
    frame_rate: Option<f64>,
    subtitle: Option<TextSubtitle>,
    /// The tracks served beside it.
    subtitle_files: Vec<ServedSubtitle>,
    /// The file, for the translations served beside it.
    media: SubtitleMedia,
    /// The work's markers, which the manifests announce.
    markers: Vec<Marker>,
    /// What the manifest signals, in its protocol's way; empty for nothing.
    chapters: Vec<StreamChapter>,
    /// The codecs of the Dolby Vision its copy keeps.
    dolby_vision_codecs: Option<String>,
}

/// A subtitle track of the file served beside a conversion.
#[derive(Debug, Clone)]
struct ServedSubtitle {
    /// Its position in the file.
    position: i32,
    format: PlayerSubtitleFormat,
    decision: StreamDecision,
    /// Set on a translation, which the transcoder does not extract.
    translated: Option<StreamTrack>,
}

/// A subtitle beside a conversion, text or pictures as TTML.
#[derive(Debug, Clone)]
struct TextSubtitle {
    format: PlayerSubtitleFormat,
    /// As stored, `fr`: what a DASH manifest's `lang` takes.
    language: Option<String>,
    /// Set on a translation, which the transcoder does not extract.
    translated: Option<StreamTrack>,
}

impl TextSubtitle {
    fn of(output: &SubtitleOutput) -> Option<Self> {
        match output {
            SubtitleOutput::Text { track, format } => Some(Self {
                format: *format,
                language: track.language.map(|tag| tag.to_string()),
                translated: track.translation.is_some().then(|| track.clone()),
            }),
            SubtitleOutput::Burn { .. } => None,
        }
    }

    fn file_name(&self) -> String {
        format!("subtitles.{}", subtitle_format(self.format).extension())
    }

    const fn mime_type(&self) -> &'static str {
        subtitle_format(self.format).mime_type()
    }
}

impl Conversion {
    /// Its subtitle files, as the player is told of them.
    fn subtitle_files(&self, id: &str, token: &str) -> Vec<SubtitleFile> {
        self.subtitle_files
            .iter()
            .map(|served| SubtitleFile {
                position: served.position,
                url: format!(
                    "/streams/{id}/subtitles/{}.{}?token={token}",
                    served.position,
                    subtitle_format(served.format).extension()
                ),
                format: served.format,
                decision: served.decision,
            })
            .collect()
    }

    /// What the player reads as separate representations: every rung when it chooses, the
    /// first when the server moves between them under one.
    fn renditions(&self) -> &[Picture] {
        match self.ladder.adaptation {
            Adaptation::Client => &self.pictures,
            Adaptation::Fixed | Adaptation::Server => &self.pictures[..1],
        }
    }
}

/// The video as it reaches the player: the file's, unless it is being re-encoded.
#[derive(Debug, Clone, Copy)]
struct Picture {
    video_bandwidth: i64,
    width: i64,
    height: i64,
    copied: bool,
}

/// The namespace of the attribute that tells, on each DASH representation, whether its track is
/// the file's or re-encoded: the schema admits foreign attributes, which players ignore.
const DELIVERY_NAMESPACE: &str = "urn:klapz:stream:delivery";

/// How a track reaches the player, as the manifests tell it for a client to show.
const fn delivery(copied: bool) -> &'static str {
    if copied {
        "remux"
    } else {
        "transcode"
    }
}

impl Picture {
    fn of(source: &klapz_core::stream::StreamSource, plan: &StreamPlan) -> Self {
        match plan.video {
            VideoAction::Copy => Self {
                video_bandwidth: i64::from(source.bitrate.unwrap_or(0)),
                width: i64::from(source.width.unwrap_or(0)),
                height: i64::from(source.height.unwrap_or(0)),
                copied: true,
            },
            VideoAction::Encode(encode) => Self {
                video_bandwidth: i64::from(encode.video_kbps) * 1000,
                width: i64::from(encode.width),
                height: i64::from(encode.height),
                copied: false,
            },
        }
    }
}

fn track(track: &StreamTrack) -> Track {
    crate::subtitle_files::engine_track(track)
}

/// Bits per second: the encoder's rate for converted audio, the track's own for a copy.
fn audio_bandwidth(plan: &StreamPlan, audio: &StreamTrack) -> i64 {
    match plan.audio {
        AudioAction::ConvertToAac => i64::from(plan.audio_kbps()) * 1000,
        AudioAction::Copy => i64::from(audio.bitrate.unwrap_or(0)),
    }
}

/// Milliseconds of a media's timeline in seconds, none below zero.
fn seconds(ms: i64) -> f64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "milliseconds of a media's timeline, far below 2^52"
    )]
    let seconds = ms.max(0) as f64 / 1000.0;
    seconds
}

/// What the transcoder does with the subtitle asked for. A translation beside the stream is
/// none of its business, served by the translations; one burned in is read from the file it is
/// kept in, `translated`.
fn subtitle_delivery(
    subtitle: &SubtitleOutput,
    translated: Option<PathBuf>,
) -> Option<SubtitleDelivery> {
    match subtitle {
        SubtitleOutput::Burn {
            track: burned,
            scale,
        } => {
            let mut track = track(burned);
            if let Some(file) = translated {
                track.index = 0;
                "subrip".clone_into(&mut track.codec);
                track.file = Some(file);
            }
            Some(SubtitleDelivery::Burn {
                track,
                scale: *scale,
            })
        }
        SubtitleOutput::Text { track: text, .. } if text.translation.is_some() => None,
        SubtitleOutput::Text {
            track: text,
            format,
        } => Some(SubtitleDelivery::Text {
            track: track(text),
            format: subtitle_format(*format),
        }),
    }
}

/// Each subtitle track of the file the player can read, in the format it would reach it in:
/// the transcoder extracts them all as the stream starts, and serves any the player switches to.
fn served_tracks(
    order: &StreamOrder,
) -> impl Iterator<Item = (&StreamTrack, PlayerSubtitleFormat)> {
    order.source.subtitles.iter().filter_map(|subtitle| {
        let format = PlayerSubtitleFormat::for_track(&subtitle.codec, &order.subtitle_formats)?;
        // A translation is text, in any text format.
        let held = if subtitle.translation.is_some() {
            format != PlayerSubtitleFormat::Ttml
        } else {
            subtitle_format(format).holds(&subtitle.codec)
        };
        held.then_some((subtitle, format))
    })
}

fn served_subtitles(order: &StreamOrder) -> Vec<ServedSubtitle> {
    served_tracks(order)
        .map(|(track, format)| ServedSubtitle {
            position: track.position,
            format,
            decision: SubtitleOutput::Text {
                track: track.clone(),
                format,
            }
            .decision(),
            translated: track.translation.is_some().then(|| track.clone()),
        })
        .collect()
}

/// The tracks the transcoder extracts as the stream starts: every one served but the
/// translations, which are made apart.
fn text_subtitles(order: &StreamOrder) -> Vec<(Track, SubtitleFormat)> {
    served_tracks(order)
        .filter(|(subtitle, _)| subtitle.translation.is_none())
        .map(|(subtitle, format)| (track(subtitle), subtitle_format(format)))
        .collect()
}

fn media_of(order: &StreamOrder) -> SubtitleMedia {
    SubtitleMedia {
        path: order.source.path.clone(),
        roots: order.source.roots.clone(),
        content_hash: order.source.content_hash.clone(),
    }
}

const fn subtitle_format(format: PlayerSubtitleFormat) -> SubtitleFormat {
    match format {
        PlayerSubtitleFormat::Ass => SubtitleFormat::Ass,
        PlayerSubtitleFormat::WebVtt => SubtitleFormat::WebVtt,
        PlayerSubtitleFormat::Srt => SubtitleFormat::Srt,
        PlayerSubtitleFormat::Ttml => SubtitleFormat::Ttml,
    }
}

const fn protocol_of(protocol: StreamProtocol) -> Protocol {
    match protocol {
        StreamProtocol::Dash => Protocol::Dash,
        StreamProtocol::Hls => Protocol::Hls,
    }
}

const fn adaptation_of(quality: StreamQuality) -> Adaptation {
    match quality {
        StreamQuality::Fixed => Adaptation::Fixed,
        StreamQuality::ServerAdaptive => Adaptation::Server,
        StreamQuality::ClientAdaptive => Adaptation::Client,
    }
}

/// `tone_map`: encodes of this source are tone-mapped. A player that displays HDR still takes a
/// copy of the video as it is; one that displays SDR never does.
fn ladder_limits(order: &StreamOrder, tone_map: bool) -> Limits {
    Limits {
        tone_map: tone_map && !order.displays_hdr(),
        max_video_kbps: order.limits.max_video_bitrate.map(|bits| bits / 1000),
        convert_audio: order.limits.convert_audio,
        adaptation: adaptation_of(order.limits.quality),
        burn_subtitle: matches!(order.subtitle, Some(SubtitleOutput::Burn { .. })),
        copy_codecs: order
            .limits
            .video_codecs
            .as_deref()
            .map_or(CopyCodecs::ANY, |names| {
                CopyCodecs::named(names.iter().map(String::as_str))
            }),
    }
}

const fn dynamic_range(range: DynamicRange) -> tone_map::DynamicRange {
    match range {
        DynamicRange::Sdr => tone_map::DynamicRange::Sdr,
        DynamicRange::Pq => tone_map::DynamicRange::Pq,
        DynamicRange::Hlg => tone_map::DynamicRange::Hlg,
        DynamicRange::DolbyVisionOnly => tone_map::DynamicRange::DolbyVisionOnly,
    }
}

/// The owner's tone mapping, `None` when it is off. A value the transcoder cannot take gives
/// way to the default: the player asked for a picture, not for a setting.
fn tone_mapping_of(values: &HashMap<&str, String>) -> Option<ToneMapping> {
    let value = |definition: &settings::SettingDefinition| {
        values
            .get(definition.key)
            .map_or(definition.default, String::as_str)
    };
    let number = |definition: &settings::SettingDefinition| value(definition).parse::<f64>().ok();
    if value(&settings::TONE_MAPPING_ENABLED) == "false" {
        return None;
    }
    let default = ToneMapping::default();
    Some(ToneMapping {
        curve: Curve::named(value(&settings::TONE_MAPPING_ALGORITHM)).unwrap_or(default.curve),
        range: OutputRange::named(value(&settings::TONE_MAPPING_RANGE)).unwrap_or(default.range),
        desaturation: number(&settings::TONE_MAPPING_DESATURATION).unwrap_or(default.desaturation),
        peak: number(&settings::TONE_MAPPING_PEAK).unwrap_or(default.peak),
        parameter: number(&settings::TONE_MAPPING_PARAMETER),
    })
}

fn stream_error(error: TranscodeError) -> StreamError {
    match error {
        TranscodeError::MissingFile => StreamError::MissingFile,
        TranscodeError::VideoNeedsTranscoding => StreamError::VideoNotConvertible,
        TranscodeError::SubtitleCannotBeBurned => StreamError::SubtitleNotDeliverable,
        TranscodeError::TooManySessions => StreamError::TooManyStreams,
        TranscodeError::Superseded => StreamError::Superseded,
        other => StreamError::Engine(Box::new(other)),
    }
}

fn narrow(value: i64) -> Option<i32> {
    i32::try_from(value).ok()
}

impl Streams {
    pub fn new(
        transcoder: Arc<Transcoder>,
        settings: Arc<dyn SettingsRepository>,
        translations: Arc<Translations>,
    ) -> Self {
        Self {
            subtitle_files: Arc::new(SubtitleFiles::new(
                Arc::clone(&transcoder),
                Arc::clone(&translations),
            )),
            transcoder,
            settings,
            translations,
            entries: Mutex::default(),
        }
    }

    /// What serves `/subtitles/…`.
    pub fn subtitle_files(&self) -> Arc<SubtitleFiles> {
        Arc::clone(&self.subtitle_files)
    }

    /// The translation a stream burns in, whole: the stream waits for it, since a picture
    /// cannot be drawn with lines that are not there yet.
    async fn burned_translation(
        &self,
        order: &StreamOrder,
    ) -> Result<Option<PathBuf>, StreamError> {
        let Some(SubtitleOutput::Burn { track, .. }) = &order.subtitle else {
            return Ok(None);
        };
        let Some(translation) = track.translation.as_deref() else {
            return Ok(None);
        };
        self.translations
            .complete(&media_of(order), translation)
            .await
            .map(Some)
            .map_err(|error| {
                tracing::warn!(%error, "a translation to burn in could not be made");
                StreamError::SubtitleNotDeliverable
            })
    }

    /// The preset and rate factor an owner chose, read at every start. Settings that cannot be
    /// read leave the stream to the defaults rather than refusing it: the player asked for a
    /// picture, not for a preset.
    async fn h264_tuning(&self) -> H264Tuning {
        let chosen = match settings::settings(self.settings.as_ref(), Some("transcoder.h264")).await
        {
            Ok(chosen) => chosen,
            Err(error) => {
                tracing::warn!(%error, "settings unreadable: the default H.264 tuning applies");
                return H264Tuning::default();
            }
        };
        let value = |definition: &settings::SettingDefinition| {
            chosen
                .iter()
                .find(|setting| setting.definition.key == definition.key)
                .map(settings::Setting::value)
        };
        H264Tuning {
            preset: value(&settings::H264_PRESET)
                .and_then(|name| H264Preset::named(&name))
                .unwrap_or_default(),
            // Empty is the rungs' own factors.
            crf: value(&settings::H264_CRF)
                .and_then(|factor| factor.parse().ok())
                .and_then(Crf::new),
        }
    }

    /// The tone mapping an owner chose. Settings that cannot be read leave the stream to the
    /// defaults, as they do the preset.
    async fn tone_mapping(&self) -> Option<ToneMapping> {
        match settings::settings(self.settings.as_ref(), Some("transcoder.tone_mapping")).await {
            Ok(listed) => {
                let values = listed
                    .iter()
                    .map(|setting| (setting.definition.key, setting.value()))
                    .collect();
                tone_mapping_of(&values)
            }
            Err(error) => {
                tracing::warn!(%error, "settings unreadable: the default tone mapping applies");
                tone_mapping_of(&HashMap::new())
            }
        }
    }

    /// Whether this conversion's encodes tone-map, and how. A source that cannot be brought to
    /// SDR here is sent as it is, and logged so that an owner finds it when the player displays
    /// SDR.
    async fn tone_map_of(&self, order: &StreamOrder) -> Option<tone_map::ToneMap> {
        let decision = tone_map::decide(
            dynamic_range(order.source.dynamic_range),
            self.tone_mapping().await,
            self.transcoder.tone_map_filters().await,
        );
        match decision {
            ToneMapDecision::ToSdr(tone_map) => Some(tone_map),
            ToneMapDecision::AsIs => None,
            ToneMapDecision::Unsupported if order.displays_hdr() => None,
            ToneMapDecision::Unsupported => {
                tracing::warn!(
                    path = %order.source.path,
                    range = ?order.source.dynamic_range,
                    "sent HDR as it is to a player that displays SDR: this transcoder cannot \
                     tone-map it, and its colors will be wrong"
                );
                None
            }
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Conversions whose process is gone, and the oldest beyond the cap. A file goes with its
    /// session.
    fn prune(&self, entries: &mut HashMap<String, Entry>) {
        entries.retain(|_, entry| !self.conversion_gone(entry));
        while entries.len() >= MAX_STREAMS {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.read_at)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
    }

    /// Records a stream and returns its id and secret.
    fn admit(&self, key: String, content: Content) -> (String, String) {
        let id = uuid::Uuid::new_v4().to_string();
        let token = klapz_core::access::new_token();
        let mut entries = self.entries();
        self.prune(&mut entries);
        let now = Instant::now();
        entries.insert(
            id.clone(),
            Entry {
                key,
                token: token.clone(),
                content,
                read_at: now,
                touched_at: now,
            },
        );
        (id, token)
    }

    fn conversion_gone(&self, entry: &Entry) -> bool {
        matches!(entry.content, Content::Converted(_)) && !self.transcoder.has_session(&entry.key)
    }

    /// The stream an address names, if its secret is the one handed out and, for a
    /// conversion, its process still runs: a stopped one is forgotten at once. Says whether
    /// this read is due to count as a sign of life for the session, too.
    fn open(&self, id: &str, token: &str) -> Option<Opened> {
        let mut entries = self.entries();
        let entry = entries.get(id)?;
        if !bool::from(entry.token.as_bytes().ct_eq(token.as_bytes())) {
            return None;
        }
        if self.conversion_gone(entry) {
            entries.remove(id);
            return None;
        }
        let entry = entries.get_mut(id)?;
        let now = Instant::now();
        entry.read_at = now;
        let touch_due = now.duration_since(entry.touched_at) >= TOUCH_INTERVAL;
        if touch_due {
            entry.touched_at = now;
        }
        Some(Opened {
            key: entry.key.clone(),
            content: entry.content.clone(),
            touch_due,
        })
    }

    /// Forgets every address of a key. Whether there was any.
    fn forget(&self, key: &str) -> bool {
        let mut entries = self.entries();
        let before = entries.len();
        entries.retain(|_, entry| entry.key != key);
        entries.len() < before
    }

    async fn convert(
        &self,
        order: StreamOrder,
        source: PathBuf,
        protocol: StreamProtocol,
    ) -> Result<StartedStream, StreamError> {
        let protocol = protocol_of(protocol);
        let text_subtitle = order.subtitle.as_ref().and_then(TextSubtitle::of);
        let measured = &order.source;
        let tone_map = self.tone_map_of(&order).await;
        let ladder = plan_ladder(
            &StreamSource {
                video_codec: &measured.video.codec,
                audio_codec: &measured.audio.codec,
                width: measured.width,
                height: measured.height,
                bits_per_second: measured.bitrate,
                frame_rate: measured.frame_rate,
            },
            protocol,
            ladder_limits(&order, tone_map.is_some()),
        )
        .map_err(stream_error)?;
        let top = *ladder.top();
        let duration_ms = measured.duration_ms.unwrap_or(0).max(0);
        let offset = (order.position_ms > 0).then(|| seconds(order.position_ms));
        let pictures = ladder
            .rungs
            .iter()
            .map(|rung| Picture::of(measured, rung))
            .collect();
        let translated = self.burned_translation(&order).await?;
        let replaced = self
            .transcoder
            .start_stream(StreamRequest {
                session: order.key.clone(),
                playback: order.playback.clone(),
                asked_at: order.asked_at,
                source,
                source_hash: measured.content_hash.clone(),
                video: track(&measured.video),
                audio: track(&measured.audio),
                ladder: ladder.clone(),
                offset,
                protocol,
                total_ms: u64::try_from(duration_ms).unwrap_or(0),
                subtitle: order
                    .subtitle
                    .as_ref()
                    .and_then(|subtitle| subtitle_delivery(subtitle, translated)),
                text_subtitles: text_subtitles(&order),
                h264: self.h264_tuning().await,
                tone_map,
                dolby_vision_profile: order.kept_dolby_vision().map(|signal| signal.profile),
            })
            .await
            .map_err(stream_error)?;

        let picture = Picture::of(measured, &top);
        let audio_bandwidth = audio_bandwidth(&top, &measured.audio);
        let conversion = Arc::new(Conversion {
            protocol,
            ladder,
            pictures,
            audio_bandwidth,
            duration_ms,
            frame_rate: measured.frame_rate,
            subtitle: text_subtitle.clone(),
            subtitle_files: served_subtitles(&order),
            media: media_of(&order),
            markers: order.markers.clone(),
            dolby_vision_codecs: order.kept_dolby_vision().map(dolby_vision_codecs),
            chapters: order.chapters,
        });
        let (id, token) = self.admit(order.key, Content::Converted(Arc::clone(&conversion)));
        let manifest = match protocol {
            Protocol::Dash => "manifest.mpd",
            Protocol::Hls => "master.m3u8",
        };
        Ok(StartedStream {
            url: format!("/streams/{id}/{manifest}?token={token}"),
            subtitles_url: text_subtitle
                .as_ref()
                .map(|subtitle| format!("/streams/{id}/{}?token={token}", subtitle.file_name())),
            subtitle_format: text_subtitle.map(|subtitle| subtitle.format),
            video: match top.video {
                VideoAction::Copy => StreamDecision::Copy,
                VideoAction::Encode(_) => StreamDecision::Transcode,
            },
            audio: match top.audio {
                AudioAction::Copy => StreamDecision::Copy,
                AudioAction::ConvertToAac => StreamDecision::Transcode,
            },
            subtitle: order.subtitle.as_ref().map(SubtitleOutput::decision),
            subtitle_files: conversion.subtitle_files(&id, &token),
            output: PlaybackOutput {
                video_bitrate: narrow(picture.video_bandwidth),
                audio_bitrate: narrow(audio_bandwidth),
                width: narrow(picture.width),
                height: narrow(picture.height),
            },
            replaced,
        })
    }
}

#[async_trait::async_trait]
impl StreamEngine for Streams {
    async fn start(&self, order: StreamOrder) -> Result<StartedStream, StreamError> {
        let source = resolve_within(&order.source.path, &order.source.roots)
            .await
            .map_err(stream_error)?;
        match order.delivery {
            Delivery::Converted(protocol) => self.convert(order, source, protocol).await,
            Delivery::Original => {
                let output = PlaybackOutput {
                    video_bitrate: order.source.bitrate,
                    audio_bitrate: order.source.audio.bitrate,
                    width: order.source.width,
                    height: order.source.height,
                };
                let (id, token) = self.admit(order.key, Content::File(source));
                Ok(StartedStream {
                    url: format!("/streams/{id}/file?token={token}"),
                    subtitles_url: None,
                    subtitle_format: None,
                    video: StreamDecision::Copy,
                    audio: StreamDecision::Copy,
                    subtitle: None,
                    subtitle_files: Vec::new(),
                    output,
                    replaced: Vec::new(),
                })
            }
        }
    }

    fn stop(&self, key: &str) -> bool {
        let forgotten = self.forget(key);
        self.transcoder.stop_session(key) || forgotten
    }

    fn touch(&self, key: &str) -> bool {
        let mut known = false;
        for entry in self.entries().values_mut() {
            if entry.key == key {
                entry.read_at = Instant::now();
                known = true;
            }
        }
        self.transcoder.ping_session(key) || known
    }

    /// Every conversion here decodes in software and encodes H.264, which is where a fallback
    /// leads: there is never a more conservative way to restart one.
    fn fall_back(&self, key: &str) -> Result<(), FallbackRefusal> {
        Err(if self.transcoder.has_session(key) {
            FallbackRefusal::Exhausted
        } else {
            FallbackRefusal::NoConversion
        })
    }

    fn idle(&self) -> Vec<String> {
        let mut keys = self.transcoder.idle_sessions();
        keys.extend(
            self.entries()
                .values()
                .filter(|entry| self.conversion_gone(entry))
                .map(|entry| entry.key.clone()),
        );
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    fn stop_if_idle(&self, key: &str) -> bool {
        if self.transcoder.stop_session_if_idle(key) {
            self.forget(key);
            return true;
        }
        let mut entries = self.entries();
        let before = entries.len();
        entries.retain(|_, entry| entry.key != key || !self.conversion_gone(entry));
        entries.len() < before
    }

    async fn stop_all(&self) {
        self.entries().clear();
        self.transcoder.stop_all_sessions().await;
    }

    async fn read_sidecar(&self, sidecar: &SidecarSource) -> Result<Vec<u8>, SidecarError> {
        let file = resolve_sidecar(&sidecar.path, &sidecar.media_path, &sidecar.roots)
            .await
            .map_err(sidecar_error)?;
        read_sidecar(&file).await.map_err(sidecar_error)
    }

    async fn remove_sidecar(&self, sidecar: &SidecarSource) -> Result<(), SidecarError> {
        let file = match resolve_sidecar(&sidecar.path, &sidecar.media_path, &sidecar.roots).await {
            Ok(file) => file,
            Err(TranscodeError::MissingFile) => return Ok(()),
            Err(error) => return Err(sidecar_error(error)),
        };
        match tokio::fs::remove_file(&file).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SidecarError::Io(error)),
        }
    }
}

fn sidecar_error(error: TranscodeError) -> SidecarError {
    match error {
        TranscodeError::SidecarTooLarge => SidecarError::TooLarge,
        TranscodeError::Io(error) => SidecarError::Io(error),
        // Not there, or not where it may be: either way there is no sidecar to open.
        _ => SidecarError::Missing,
    }
}

/// The sessions, their streams and the locks between them: what the stream routes reach, and
/// what ends sessions outside a request (the sweep, startup and shutdown).
#[derive(Debug, Clone)]
pub struct Sessions {
    pub streams: Arc<Streams>,
    pub playback: Arc<dyn PlaybackRepository>,
    pub locks: Arc<SessionLocks>,
}

impl Sessions {
    pub fn lifecycle(&self) -> Lifecycle<'_> {
        Lifecycle {
            sessions: self.playback.as_ref(),
            streams: self.streams.as_ref(),
            locks: &self.locks,
        }
    }

    /// The stream an address names, the read counting for its session when due. A stream whose
    /// session is gone is stopped, and answers as one that never existed.
    async fn open(&self, id: &str, secret: &Secret) -> Result<(String, Content), Refusal> {
        let token = secret.token.as_deref().ok_or(Refusal::NotFound)?;
        let opened = self.streams.open(id, token).ok_or(Refusal::NotFound)?;
        if opened.touch_due {
            match self
                .lifecycle()
                .read(&opened.key, klapz_core::now_epoch())
                .await
            {
                Ok(true) => {}
                Ok(false) => return Err(Refusal::NotFound),
                // Failing to record a sign of life is no reason to cut a film off.
                Err(error) => tracing::warn!(%error, "could not keep a playback session alive"),
            }
        }
        Ok((opened.key, opened.content))
    }

    async fn conversion(
        &self,
        id: &str,
        secret: &Secret,
    ) -> Result<(String, Arc<Conversion>), Refusal> {
        match self.open(id, secret).await? {
            (key, Content::Converted(conversion)) => Ok((key, conversion)),
            (_, Content::File(_)) => Err(Refusal::NotFound),
        }
    }
}

/// A stream an address opened.
struct Opened {
    key: String,
    content: Content,
    touch_due: bool,
}

pub fn router(routes: Sessions) -> Router {
    Router::new()
        .route("/streams/{id}/manifest.mpd", get(dash))
        .route("/streams/{id}/master.m3u8", get(master_playlist))
        .route("/streams/{id}/file", get(original))
        .route("/streams/{id}/chapters.json", get(apple_chapters))
        .route("/streams/{id}/{name}", get(subtitles))
        .route("/streams/{id}/subtitles/{name}", get(subtitle_file))
        .route("/streams/{id}/{rendition}/{part}", get(rendition_part))
        .with_state(routes)
}

#[derive(Debug, Deserialize)]
struct Secret {
    token: Option<String>,
}

/// Why a stream's route answers without its content.
#[derive(Debug)]
enum Refusal {
    /// No such stream, or not this secret: the two answer alike.
    NotFound,
    Failed(TranscodeError),
}

impl From<TranscodeError> for Refusal {
    fn from(error: TranscodeError) -> Self {
        match error {
            TranscodeError::UnknownSession | TranscodeError::UnknownSegment => Self::NotFound,
            other => Self::Failed(other),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND.into_response(),
            Self::Failed(error) => {
                tracing::warn!(%error, "a stream could not be served");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}

/// Where a stream's files are, and the query that opens them.
struct Address<'a> {
    base: String,
    query: &'a str,
}

impl<'a> Address<'a> {
    fn new(id: &str, query: &'a str) -> Self {
        Self {
            base: format!("/streams/{id}"),
            query,
        }
    }
}

/// `Range`, conditional requests and the content type come from `ServeFile`.
async fn serve(path: PathBuf, request: Request) -> Response {
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    }
}

/// A segment made of a rung's pieces, one after the other: whole segments only, so no `Range`.
async fn serve_pieces(paths: Vec<PathBuf>, content_type: &'static str) -> Response {
    let mut length = 0;
    for path in &paths {
        match tokio::fs::metadata(path).await {
            Ok(metadata) => length += metadata.len(),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        }
    }
    let pieces = futures_util::stream::iter(paths).then(|path| async move {
        let mut file = tokio::fs::File::open(path).await?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(Bytes::from(bytes))
    });
    (
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
        ],
        Body::from_stream(pieces),
    )
        .into_response()
}

/// Reports how long the body took to send, from its first byte to its last, once it is whole:
/// the wait for the process to write the segment came before and is not in it.
fn measured(response: Response, report: impl FnOnce(adapt::Delivery) + Send + 'static) -> Response {
    // An empty segment, past the end of the media, says nothing about the link.
    let empty = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .is_some_and(|length| length == "0");
    if response.status() != StatusCode::OK || empty {
        return response;
    }
    let (parts, body) = response.into_parts();
    // With a length declared, the connection stops reading the body at its last byte and never
    // asks for the end of the stream.
    let length = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    let state = (
        body.into_data_stream(),
        0_u64,
        None::<Instant>,
        Some(report),
    );
    let stream = futures_util::stream::unfold(
        state,
        move |(mut data, bytes, began, mut report)| async move {
            let began = began.unwrap_or_else(Instant::now);
            match data.next().await {
                Some(Ok(chunk)) => {
                    let bytes = bytes + chunk.len() as u64;
                    if length.is_some_and(|length| bytes >= length) {
                        if let Some(report) = report.take() {
                            report(adapt::Delivery {
                                bytes,
                                sending: began.elapsed(),
                            });
                        }
                    }
                    Some((Ok(chunk), (data, bytes, Some(began), report)))
                }
                // A send that failed says nothing about how fast the player reads.
                Some(Err(error)) => Some((Err(error), (data, bytes, Some(began), None))),
                None => {
                    if let Some(report) = report {
                        report(adapt::Delivery {
                            bytes,
                            sending: began.elapsed(),
                        });
                    }
                    None
                }
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(stream))
}

/// `GET /streams/{id}/file`: the file as it is.
async fn original(
    State(routes): State<Sessions>,
    Path(id): Path<String>,
    Query(secret): Query<Secret>,
    request: Request,
) -> Result<Response, Refusal> {
    match routes.open(&id, &secret).await? {
        (_, Content::File(path)) => Ok(serve(path, request).await),
        (_, Content::Converted(_)) => Err(Refusal::NotFound),
    }
}

/// `GET /streams/{id}/manifest.mpd`: the reference's DASH manifest, whole and static, with a
/// video representation per rendition.
///
/// A copy's codec strings are known only to the process, and read from the manifest it writes.
/// An encode's are fixed: the reference announces them at once, and so does this.
async fn dash(
    State(routes): State<Sessions>,
    Path(id): Path<String>,
    Query(secret): Query<Secret>,
) -> Result<Response, Refusal> {
    let (key, conversion) = routes.conversion(&id, &secret).await?;
    if conversion.protocol != Protocol::Dash {
        return Err(Refusal::NotFound);
    }
    let written = if conversion.ladder.copies() {
        routes.streams.transcoder.session_manifest(&key).await?
    } else {
        String::new()
    };
    let token = secret.token.as_deref().unwrap_or_default();
    let query = format!("?token={token}");
    let body = dash_manifest(&DashManifest {
        address: &Address::new(&id, &query),
        duration_ms: conversion.duration_ms,
        segment_seconds: conversion.ladder.segment_seconds(Protocol::Dash),
        pictures: conversion.renditions(),
        audio_bandwidth: conversion.audio_bandwidth,
        audio_copied: conversion.ladder.top().audio == AudioAction::Copy,
        written: &written,
        subtitle: conversion.subtitle.as_ref(),
        markers: &conversion.markers,
        chapters: &conversion.chapters,
        dolby_vision: conversion.dolby_vision_codecs.as_deref(),
    });
    Ok(([(header::CONTENT_TYPE, "application/dash+xml")], body).into_response())
}

fn playlist(body: String) -> Response {
    (
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        body,
    )
        .into_response()
}

/// `GET /streams/{id}/master.m3u8`: a variant per rendition, one unless the player chooses.
async fn master_playlist(
    State(routes): State<Sessions>,
    Path(id): Path<String>,
    Query(secret): Query<Secret>,
) -> Result<Response, Refusal> {
    let (_, conversion) = routes.conversion(&id, &secret).await?;
    if conversion.protocol != Protocol::Hls {
        return Err(Refusal::NotFound);
    }
    let token = secret.token.as_deref().unwrap_or_default();
    let query = format!("?token={token}");
    Ok(playlist(master_variants(
        &conversion,
        &Address::new(&id, &query),
    )))
}

fn master_variants(conversion: &Conversion, address: &Address<'_>) -> String {
    let Address { base, query } = address;
    let audio_bits = match conversion.ladder.top().audio {
        AudioAction::Copy => 0,
        AudioAction::ConvertToAac => conversion.audio_bandwidth,
    };
    let frame_rate = conversion
        .frame_rate
        .map_or_else(String::new, |rate| format!(",FRAME-RATE={rate:.6}"));
    let mut text = "#EXTM3U\n".to_owned();
    if !conversion.chapters.is_empty() {
        let _ = writeln!(
            text,
            "#EXT-X-SESSION-DATA:DATA-ID=\"{APPLE_CHAPTERS}\",URI=\"{base}/chapters.json{query}\""
        );
    }
    if conversion.ladder.adaptation == Adaptation::Client {
        // Every rung's segments start on the same key frames: a player may switch at any one.
        text.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    }
    for (rendition, picture) in conversion.renditions().iter().enumerate() {
        let resolution = if picture.width > 0 && picture.height > 0 {
            format!(",RESOLUTION={}x{}", picture.width, picture.height)
        } else {
            String::new()
        };
        // Writing to a `String` cannot fail. A client ignores an attribute it does not know.
        let _ = write!(
            text,
            "#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH={}{resolution}{frame_rate},\
             X-KLAPZ-DELIVERY={}\n\
             {base}/{rendition}/index.m3u8{query}\n",
            picture.video_bandwidth + audio_bits,
            delivery(picture.copied).to_ascii_uppercase(),
        );
    }
    text
}

/// The `DATA-ID` Apple reads an HLS stream's chapters under.
const APPLE_CHAPTERS: &str = "com.apple.hls.chapters";

/// `GET /streams/{id}/chapters.json`: the chapters an HLS stream's master playlist names.
async fn apple_chapters(
    State(routes): State<Sessions>,
    Path(id): Path<String>,
    Query(secret): Query<Secret>,
) -> Result<Response, Refusal> {
    let (_, conversion) = routes.conversion(&id, &secret).await?;
    if conversion.protocol != Protocol::Hls || conversion.chapters.is_empty() {
        return Err(Refusal::NotFound);
    }
    Ok(axum::Json(apple_chapter_document(&conversion.chapters)).into_response())
}

/// Apple's JSON chapter format: an entry per chapter, numbered from 1, its start and duration
/// in seconds and its titles, one per language the file names it in, else its one title
/// without a language. A chapter the file does not name has no `titles`, and a player names
/// it itself.
fn apple_chapter_document(chapters: &[StreamChapter]) -> serde_json::Value {
    chapters
        .iter()
        .zip(1_u32..)
        .map(|(chapter, number)| {
            let start = chapter.start_ms.max(0);
            let mut entry = serde_json::json!({
                "chapter": number,
                "start-time": seconds(start),
                "duration": seconds(chapter.end_ms - start),
            });
            if !chapter.titles.is_empty() {
                entry["titles"] = chapter
                    .titles
                    .iter()
                    .map(|title| {
                        serde_json::json!({ "language": title.language.to_string(), "title": title.title })
                    })
                    .collect();
            } else if let Some(title) = &chapter.title {
                entry["titles"] = serde_json::json!([{ "title": title }]);
            }
            entry
        })
        .collect()
}

/// What a rendition's address names: `index.m3u8`, `00012.ts`, `header` or `12.m4s`.
fn numbered(part: &str, extension: &str) -> Option<u32> {
    part.strip_suffix(extension)?.parse().ok()
}

/// `GET /streams/{id}/{rendition}/…`: an HLS rendition's playlist and segments, a DASH
/// rendition's video, and the DASH audio under `audio`.
async fn rendition_part(
    State(routes): State<Sessions>,
    Path((id, rendition, part)): Path<(String, String, String)>,
    Query(secret): Query<Secret>,
    request: Request,
) -> Result<Response, Refusal> {
    let (key, conversion) = routes.conversion(&id, &secret).await?;
    let server_adapted = conversion.ladder.adaptation == Adaptation::Server;
    let report = {
        let transcoder = Arc::clone(&routes.streams.transcoder);
        let key = key.clone();
        move |delivery| transcoder.record_delivery(&key, delivery)
    };
    match conversion.protocol {
        Protocol::Hls => {
            let rendition: usize = rendition.parse().map_err(|_| Refusal::NotFound)?;
            if part == "index.m3u8" {
                let output = routes
                    .streams
                    .transcoder
                    .session_output(&key, rendition)
                    .await?;
                let query = format!("?token={}", secret.token.as_deref().unwrap_or_default());
                return Ok(playlist(hls_playlist(
                    &output,
                    &Address::new(&id, &query),
                    rendition,
                    &conversion.markers,
                )));
            }
            let number = numbered(&part, ".ts").ok_or(Refusal::NotFound)?;
            let files = routes
                .streams
                .transcoder
                .session_segment(&key, rendition, number)
                .await?;
            let response = served(files, "video/mp2t", request).await;
            Ok(if server_adapted {
                measured(response, report)
            } else {
                response
            })
        }
        Protocol::Dash => {
            let track = if rendition == "audio" {
                DashTrack::Audio
            } else {
                DashTrack::Video(rendition.parse().map_err(|_| Refusal::NotFound)?)
            };
            if part == "header" {
                let path = routes.streams.transcoder.dash_header(&key, track).await?;
                return Ok(serve(path, request).await);
            }
            let number = numbered(&part, ".m4s").ok_or(Refusal::NotFound)?;
            let files = routes
                .streams
                .transcoder
                .dash_chunk(&key, track, number)
                .await?;
            let content_type = dash_segment_type(&files);
            let response = served(files, content_type, request).await;
            Ok(match track {
                DashTrack::Video(_) if server_adapted => measured(response, report),
                _ => response,
            })
        }
    }
}

/// A DASH segment's type, after the file the process wrote: `WebM` for copied VP8.
fn dash_segment_type(files: &[PathBuf]) -> &'static str {
    match files.first().and_then(|file| file.extension()) {
        Some(extension) if extension == "webm" => "video/webm",
        _ => "video/mp4",
    }
}

/// No file is a segment past the end of the media, answered empty: the manifest, laid from the
/// stated duration, can list one more than the process found, and a `404` there stops a player.
async fn served(mut files: Vec<PathBuf>, content_type: &'static str, request: Request) -> Response {
    match files.len() {
        1 => serve(files.remove(0), request).await,
        _ => serve_pieces(files, content_type).await,
    }
}

/// `GET /streams/{id}/subtitles.{vtt,ass,srt,ttml}`: the stream's subtitle, whole, under the
/// extension of the format it was started with. Answered at once, the body following when the
/// extraction begun with the stream is done: over a network share it can take longer than the
/// server lets a response wait for its head. A failed extraction ends the body empty.
async fn subtitles(
    State(routes): State<Sessions>,
    Path((id, name)): Path<(String, String)>,
    Query(secret): Query<Secret>,
) -> Result<Response, Refusal> {
    let (key, conversion) = routes.conversion(&id, &secret).await?;
    let Some(subtitle) = conversion
        .subtitle
        .as_ref()
        .filter(|subtitle| subtitle.file_name() == name)
    else {
        return Err(Refusal::NotFound);
    };
    if let Some(translated) = &subtitle.translated {
        return Ok(translated_response(&routes, &conversion, translated, subtitle.format).await);
    }
    let transcoder = Arc::clone(&routes.streams.transcoder);
    Ok(whole_subtitle(subtitle.mime_type(), async move {
        transcoder.subtitles(&key).await
    }))
}

/// `GET /streams/{id}/subtitles/{position}.{vtt,ass,srt,ttml}`: a track of the stream's file
/// the player can switch to, served as [`subtitles`] serves the one asked for.
async fn subtitle_file(
    State(routes): State<Sessions>,
    Path((id, name)): Path<(String, String)>,
    Query(secret): Query<Secret>,
) -> Result<Response, Refusal> {
    let (key, conversion) = routes.conversion(&id, &secret).await?;
    let (position, extension) = name.split_once('.').ok_or(Refusal::NotFound)?;
    let position: i32 = position.parse().map_err(|_| Refusal::NotFound)?;
    let Some(served) = conversion.subtitle_files.iter().find(|served| {
        served.position == position && subtitle_format(served.format).extension() == extension
    }) else {
        return Err(Refusal::NotFound);
    };
    if let Some(translated) = &served.translated {
        return Ok(translated_response(&routes, &conversion, translated, served.format).await);
    }
    let format = subtitle_format(served.format);
    let transcoder = Arc::clone(&routes.streams.transcoder);
    Ok(whole_subtitle(format.mime_type(), async move {
        transcoder.subtitle_file(&key, position).await
    }))
}

/// A translation beside a conversion, followed as it is made.
async fn translated_response(
    routes: &Sessions,
    conversion: &Conversion,
    track: &StreamTrack,
    format: PlayerSubtitleFormat,
) -> Response {
    let translations = &routes.streams.translations;
    match translation_body(translations, &conversion.media, track, format).await {
        Ok(body) => subtitle_response(format, body),
        Err(status) => status.into_response(),
    }
}

/// A subtitle answered at once, its body following when the extraction is done. A failed
/// extraction ends the body empty.
fn whole_subtitle(
    mime_type: &str,
    extraction: impl std::future::Future<Output = Result<(Vec<u8>, SubtitleFormat), TranscodeError>>
        + Send
        + 'static,
) -> Response {
    let body = futures_util::stream::once(async move {
        let bytes = match extraction.await {
            Ok((bytes, _)) => Bytes::from(bytes),
            Err(error) => {
                tracing::warn!(%error, "a stream's subtitle could not be served");
                Bytes::new()
            }
        };
        Ok::<_, std::convert::Infallible>(bytes)
    });
    (
        [(header::CONTENT_TYPE, format!("{mime_type}; charset=utf-8"))],
        Body::from_stream(body),
    )
        .into_response()
}

struct DashManifest<'a> {
    address: &'a Address<'a>,
    duration_ms: i64,
    segment_seconds: u32,
    /// The video representations, best first.
    pictures: &'a [Picture],
    audio_bandwidth: i64,
    audio_copied: bool,
    /// The manifest the process wrote, which alone states a copy's codecs.
    written: &'a str,
    subtitle: Option<&'a TextSubtitle>,
    markers: &'a [Marker],
    chapters: &'a [StreamChapter],
    /// The codecs of the Dolby Vision the copy keeps, which the transcoder does not name.
    dolby_vision: Option<&'a str>,
}

/// The value of `name` on the `Representation` element with this id.
fn representation_attribute<'a>(written: &'a str, id: u32, name: &str) -> Option<&'a str> {
    let opening = format!("<Representation id=\"{id}\"");
    let element = &written[written.find(&opening)?..];
    let element = &element[..element.find('>')?];
    let key = format!("{name}=\"");
    let value = &element[element.find(&key)? + key.len()..];
    Some(&value[..value.find('"')?])
}

/// Dolby Vision as a DASH manifest names it, from its configuration record: the copy's init
/// segment carries the record, but the transcoder names only HEVC's base layer, or nothing under
/// profile 5's `dvh1` sample entry.
fn dolby_vision_codecs(signal: DolbyVisionSignal) -> String {
    format!("dvh1.{:02}.{:02}", signal.profile, signal.level)
}

/// The copy's codecs: its Dolby Vision's when it keeps it, the transcoder's otherwise. A
/// transcoder that cannot name them writes them empty (HEVC copied from Matroska, before
/// klapz-ffmpeg read its hvcC), and a player drops a representation it cannot name: `None`.
fn copied_codecs<'a>(manifest: &DashManifest<'a>) -> Option<&'a str> {
    if manifest.dolby_vision.is_some() {
        return manifest.dolby_vision;
    }
    match representation_attribute(manifest.written, 0, "codecs") {
        Some("") => None,
        written => Some(written.unwrap_or(ENCODED_VIDEO_CODECS)),
    }
}

fn dash_manifest(manifest: &DashManifest<'_>) -> String {
    let Address { base, query } = manifest.address;
    let seconds = manifest.duration_ms / 1000;
    let duration = format!(
        "PT{}H{}M{}S",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    let template = format!(
        "<SegmentTemplate timescale=\"1\" duration=\"{segment}\" \
         initialization=\"{base}/$RepresentationID$/header{query}\" \
         media=\"{base}/$RepresentationID$/$Number$.m4s{query}\" startNumber=\"0\">\n\
         \t\t\t</SegmentTemplate>",
        segment = manifest.segment_seconds
    );
    let copied_codecs = copied_codecs(manifest);
    // WebM for copied VP8.
    let copied_type =
        representation_attribute(manifest.written, 0, "mimeType").unwrap_or("video/mp4");
    // Beside encodes, a copy the transcoder could not name is left out: announcing it would only
    // hide it.
    let encodes = manifest.pictures.iter().any(|picture| !picture.copied);
    if copied_codecs.is_none() && manifest.pictures.iter().any(|picture| picture.copied) {
        tracing::warn!(
            beside_encodes = encodes,
            "the transcoder named no codecs for the copied video"
        );
    }
    let audio_codecs =
        representation_attribute(manifest.written, 1, "codecs").unwrap_or("mp4a.40.2");
    let sampling =
        representation_attribute(manifest.written, 1, "audioSamplingRate").unwrap_or("48000");
    let channels = manifest
        .written
        .find("audio_channel_configuration")
        .map(|at| &manifest.written[at..])
        .and_then(|rest| rest.split("value=\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("2");
    let mut videos = String::new();
    for (rendition, picture) in manifest.pictures.iter().enumerate() {
        let (mime_type, codecs) = match (picture.copied, copied_codecs) {
            (false, _) => ("video/mp4", ENCODED_VIDEO_CODECS),
            (true, Some(codecs)) => (copied_type, codecs),
            (true, None) if encodes => continue,
            (true, None) => (copied_type, ""),
        };
        // Writing to a `String` cannot fail.
        let _ = write!(
            videos,
            "\t\t\t<Representation id=\"{rendition}\" mimeType=\"{mime_type}\" codecs=\"{codecs}\" \
             bandwidth=\"{}\" width=\"{}\" height=\"{}\" klapz:delivery=\"{}\">\n\
             \t\t\t</Representation>\n",
            picture.video_bandwidth,
            picture.width,
            picture.height,
            delivery(picture.copied),
        );
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <MPD xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"\n\
         \txmlns=\"urn:mpeg:dash:schema:mpd:2011\"\n\
         \txmlns:xlink=\"http://www.w3.org/1999/xlink\"\n\
         \txmlns:klapz=\"{DELIVERY_NAMESPACE}\"\n\
         \txmlns:marker=\"{MARKER_SCHEME}\"\n\
         \txsi:schemaLocation=\"urn:mpeg:dash:schema:mpd:2011 http://standards.iso.org/ittf/PubliclyAvailableStandards/MPEG-DASH_schema_files/DASH-MPD.xsd\"\n\
         \tprofiles=\"urn:mpeg:dash:profile:isoff-live:2011\"\n\
         \ttype=\"static\"\n\
         \tmediaPresentationDuration=\"{duration}\"\n\
         \tmaxSegmentDuration=\"PT{longest}S\"\n\
         \tminBufferTime=\"PT10S\">\n\
         \t<Period start=\"PT0S\" id=\"0\" duration=\"{duration}\">\n\
         {chapters}\
         {events}\
         \t\t<AdaptationSet segmentAlignment=\"true\">\n\
         \t\t\t{template}\n\
         {videos}\
         \t\t</AdaptationSet>\n\
         \t\t<AdaptationSet segmentAlignment=\"true\">\n\
         \t\t\t{template}\n\
         \t\t\t<Representation id=\"audio\" mimeType=\"audio/mp4\" codecs=\"{audio_codecs}\" \
         bandwidth=\"{audio}\" audioSamplingRate=\"{sampling}\" klapz:delivery=\"{audio_delivery}\">\n\
         \t\t\t\t<AudioChannelConfiguration \
         schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" \
         value=\"{channels}\"/>\n\
         \t\t\t</Representation>\n\
         \t\t</AdaptationSet>\n\
         {subtitles}\
         \t</Period>\n\
         </MPD>\n",
        longest = manifest.segment_seconds * 2,
        audio = manifest.audio_bandwidth,
        audio_delivery = delivery(manifest.audio_copied),
        chapters = scte35_chapters(manifest.chapters),
        subtitles = manifest.subtitle.map_or_else(String::new, |subtitle| {
            subtitle_adaptation(subtitle, manifest.address)
        }),
        events = dash_events(manifest.markers),
    )
}

/// The scheme markers are announced under, and the namespace of the attribute that tells final
/// credits in DASH.
const MARKER_SCHEME: &str = "urn:klapz:marker";

/// The kinds a manifest announces, by the name it gives them.
const ANNOUNCED: [(MarkerKind, &str); 3] = [
    (MarkerKind::Intro, "intro"),
    (MarkerKind::Credits, "credits"),
    (MarkerKind::Commercial, "commercial"),
];

/// The markers of `kind` a player can skip, with their end: a span, not a point.
fn spans_of(markers: &[Marker], kind: MarkerKind) -> impl Iterator<Item = (&Marker, i64)> {
    markers
        .iter()
        .filter(move |marker| marker.kind == kind)
        .filter_map(|marker| {
            let end = marker.end_ms.filter(|end| *end > marker.start_ms)?;
            Some((marker, end))
        })
}

/// An `EventStream` per kind, its events in milliseconds from the start of the period.
fn dash_events(markers: &[Marker]) -> String {
    let mut text = String::new();
    for (kind, name) in ANNOUNCED {
        let mut events = spans_of(markers, kind).peekable();
        if events.peek().is_none() {
            continue;
        }
        // Writing to a `String` cannot fail.
        let _ = writeln!(
            text,
            "\t\t<EventStream schemeIdUri=\"{MARKER_SCHEME}\" value=\"{name}\" timescale=\"1000\">"
        );
        for (marker, end) in events {
            let _ = writeln!(
                text,
                "\t\t\t<Event id=\"{}\" presentationTime=\"{}\" duration=\"{}\"{}/>",
                marker.id.get(),
                marker.start_ms,
                end - marker.start_ms,
                if marker.is_final {
                    " marker:final=\"true\""
                } else {
                    ""
                },
            );
        }
        text.push_str("\t\t</EventStream>\n");
    }
    text
}

/// An `EXT-X-DATERANGE` per marker, dated from the epoch the playlist's program time starts at.
fn hls_date_ranges(markers: &[Marker]) -> String {
    let mut text = String::new();
    for (kind, name) in ANNOUNCED {
        for (marker, end) in spans_of(markers, kind) {
            let seconds = seconds(end - marker.start_ms);
            // Writing to a `String` cannot fail.
            let _ = writeln!(
                text,
                "#EXT-X-DATERANGE:ID=\"marker-{}\",CLASS=\"{MARKER_SCHEME}\",START-DATE=\"{}\",\
                 DURATION={seconds:.3},X-KIND=\"{name}\"{}",
                marker.id.get(),
                epoch_date(marker.start_ms),
                if marker.is_final {
                    ",X-FINAL=\"YES\""
                } else {
                    ""
                },
            );
        }
    }
    text
}

/// The program time `ms` after the Unix epoch, as HLS writes it. A media file lasts less than a
/// month, so a day of January is enough.
fn epoch_date(ms: i64) -> String {
    let ms = ms.max(0);
    format!(
        "1970-01-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 86_400_000 + 1,
        ms / 3_600_000 % 24,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// What dates the markers, then the markers, before the first segment: nothing without any, so
/// that a playlist without markers stays the reference's.
fn program_time(markers: &[Marker]) -> String {
    let ranges = hls_date_ranges(markers);
    if ranges.is_empty() {
        return ranges;
    }
    format!("#EXT-X-PROGRAM-DATE-TIME:{}\n{ranges}", epoch_date(0))
}

/// The namespace of SCTE-35's XML schema, which `urn:scte:scte35:2013:xml` events are written in.
const SCTE35_NAMESPACE: &str = "http://www.scte.org/schemas/35/2016";

/// SCTE-35's clock, which its splice times and durations count in.
const SCTE35_TICKS_PER_MS: i64 = 90;

/// The chapters as an `EventStream` of SCTE-35 time signals: a Chapter Start (`0x20`) and a
/// Chapter End (`0x21`) each, sharing one segmentation event. DASH defines no chapters, and
/// SCTE-35's segmentation types are the nearest standard. Placed before the adaptation sets, as
/// the schema orders a period's children; nothing when there are no chapters.
fn scte35_chapters(chapters: &[StreamChapter]) -> String {
    const CHAPTER_START: u8 = 0x20;
    const CHAPTER_END: u8 = 0x21;
    if chapters.is_empty() {
        return String::new();
    }
    let mut text = format!(
        "\t\t<EventStream schemeIdUri=\"urn:scte:scte35:2013:xml\" timescale=\"1000\" \
         xmlns:scte35=\"{SCTE35_NAMESPACE}\">\n"
    );
    for (chapter, number) in chapters.iter().zip(1_u32..) {
        let start = chapter.start_ms.max(0);
        let end = chapter.end_ms.max(start);
        let signals = [
            (number * 2 - 1, start, CHAPTER_START, Some(end - start)),
            (number * 2, end, CHAPTER_END, None),
        ];
        for (id, at, type_id, duration) in signals {
            let event_duration =
                duration.map_or_else(String::new, |ms| format!(" duration=\"{ms}\""));
            let segmentation_duration = duration.map_or_else(String::new, |ms| {
                format!(" segmentationDuration=\"{}\"", ms * SCTE35_TICKS_PER_MS)
            });
            // Writing to a `String` cannot fail.
            let _ = write!(
                text,
                "\t\t\t<Event presentationTime=\"{at}\"{event_duration} id=\"{id}\">\n\
                 \t\t\t\t<scte35:SpliceInfoSection>\n\
                 \t\t\t\t\t<scte35:TimeSignal><scte35:SpliceTime ptsTime=\"{pts}\"/></scte35:TimeSignal>\n\
                 \t\t\t\t\t<scte35:SegmentationDescriptor segmentationEventId=\"{number}\" \
                 segmentationTypeId=\"{type_id}\"{segmentation_duration}/>\n\
                 \t\t\t\t</scte35:SpliceInfoSection>\n\
                 \t\t\t</Event>\n",
                pts = at * SCTE35_TICKS_PER_MS,
            );
        }
    }
    text.push_str("\t\t</EventStream>\n");
    text
}

/// The subtitle's adaptation set: the whole file as the one segment of its representation,
/// which players read as a text track when it has no segment template.
fn subtitle_adaptation(subtitle: &TextSubtitle, address: &Address<'_>) -> String {
    let Address { base, query } = address;
    // Written into the manifest as it is stored only when it is a tag of letters, digits and
    // hyphens.
    let lang = subtitle
        .language
        .as_deref()
        .filter(|tag| {
            !tag.is_empty()
                && tag
                    .chars()
                    .all(|letter| letter.is_ascii_alphanumeric() || letter == '-')
        })
        .map_or_else(String::new, |tag| format!(" lang=\"{tag}\""));
    format!(
        "\t\t<AdaptationSet contentType=\"text\" mimeType=\"{mime}\"{lang}>\n\
         \t\t\t<Role schemeIdUri=\"urn:mpeg:dash:role:2011\" value=\"subtitle\"/>\n\
         \t\t\t<Representation id=\"subtitles\" bandwidth=\"0\">\n\
         \t\t\t\t<BaseURL>{base}/{file}{query}</BaseURL>\n\
         \t\t\t</Representation>\n\
         \t\t</AdaptationSet>\n",
        mime = subtitle.mime_type(),
        file = subtitle.file_name(),
    )
}

/// The reference builds the whole playlist up front from the media's duration: a fake VOD list
/// that already ends in `#EXT-X-ENDLIST` while the process is still writing, so a player learns
/// the real length at once instead of watching it grow. A remux cuts its segments on the file's
/// own key frames, close to these nominal boundaries. With no duration we fall back to listing
/// the segments that exist.
fn hls_playlist(
    output: &Output,
    address: &Address<'_>,
    rendition: usize,
    markers: &[Marker],
) -> String {
    let Address { base, query } = address;
    let base = format!("{base}/{rendition}");
    let seconds = output.segment_seconds.max(1);
    let segment_ms = u64::from(seconds) * 1000;
    if output.total_ms == 0 {
        return growing_playlist(output, &base, query, markers);
    }
    let full = output.total_ms / segment_ms;
    let remainder = output.total_ms % segment_ms;
    let mut text = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{seconds}\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-MEDIA-SEQUENCE:0\n"
    );
    text.push_str(&program_time(markers));
    for number in 0..full {
        // Writing to a `String` cannot fail.
        let _ = write!(
            text,
            "#EXTINF:{seconds}, nodesc\n{base}/{number:05}.ts{query}\n"
        );
    }
    if remainder > 0 {
        // The reference prints the remainder rounded to a whole second, never below one.
        let last = ((remainder + 500) / 1000).max(1);
        let _ = write!(text, "#EXTINF:{last}, nodesc\n{base}/{full:05}.ts{query}\n");
    }
    text.push_str("#EXT-X-ENDLIST\n");
    text
}

/// The playlist as segments arrive, used only when the media's duration is unknown.
fn growing_playlist(output: &Output, base: &str, query: &str, markers: &[Marker]) -> String {
    let longest = output
        .segments
        .iter()
        .map(|segment| segment.seconds)
        .fold(10.0_f64, f64::max);
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-ALLOW-CACHE:NO\n\
         #EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-MEDIA-SEQUENCE:0\n",
        longest.ceil()
    );
    text.push_str(&program_time(markers));
    for segment in &output.segments {
        // Writing to a `String` cannot fail.
        let _ = write!(
            text,
            "#EXTINF:{:.6}, nodesc\n{base}/{:05}.ts{query}\n",
            segment.seconds, segment.number
        );
    }
    if output.ended {
        text.push_str("#EXT-X-ENDLIST\n");
    }
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::body::to_bytes;
    use klapz_core::playback::NewPlaybackSession;
    use klapz_core::testing::InMemoryPlayback;
    use klapz_transcoder::session::Segment;

    use super::*;

    const ADDRESS: &str = "?token=t0";

    #[test]
    fn every_preset_an_owner_can_choose_is_one_the_transcoder_knows() {
        let klapz_core::settings::SettingKind::Choice(choices) = settings::H264_PRESET.kind else {
            panic!("the preset is a choice");
        };
        let known: Vec<&str> = H264Preset::ALL.iter().map(|preset| preset.name()).collect();
        assert_eq!(choices, known);
        assert_eq!(settings::H264_PRESET.default, H264Preset::default().name());
    }

    #[test]
    fn every_rate_factor_an_owner_can_choose_is_one_x264_takes() {
        let klapz_core::settings::SettingKind::Integer {
            minimum,
            maximum,
            optional,
        } = settings::H264_CRF.kind
        else {
            panic!("the rate factor is an integer");
        };
        assert_eq!(
            (minimum, maximum),
            (i64::from(Crf::MIN), i64::from(Crf::MAX))
        );
        // Empty by default, so that every rung keeps the factor measured for it.
        assert!(optional);
        assert_eq!(settings::H264_CRF.default, "");
    }

    #[test]
    fn every_tone_mapping_choice_is_one_the_transcoder_knows() {
        let choices = |definition: &settings::SettingDefinition| {
            let klapz_core::settings::SettingKind::Choice(choices) = definition.kind else {
                panic!("{} is a choice", definition.key);
            };
            choices
        };
        let curves: Vec<&str> = Curve::ALL.iter().map(|curve| curve.name()).collect();
        assert_eq!(choices(&settings::TONE_MAPPING_ALGORITHM), curves);
        let ranges: Vec<&str> = OutputRange::ALL.iter().map(|range| range.name()).collect();
        assert_eq!(choices(&settings::TONE_MAPPING_RANGE), ranges);
        // The settings' defaults are the transcoder's.
        assert_eq!(
            tone_mapping_of(&HashMap::new()),
            Some(ToneMapping::default())
        );
    }

    async fn choose(
        repository: &klapz_core::testing::InMemorySettings,
        key: &str,
        value: Option<&str>,
    ) {
        let chosen = [klapz_core::settings::SettingUpdate {
            key: key.to_owned(),
            value: value.map(str::to_owned),
        }];
        settings::update_settings(repository, None, &chosen, klapz_core::UserId::new(1), 0)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_stream_takes_the_tone_mapping_an_owner_chose() {
        let repository = Arc::new(klapz_core::testing::InMemorySettings::default());
        let streams = engine(repository.clone());
        let chosen = |pairs: &[(&settings::SettingDefinition, &str)]| {
            pairs
                .iter()
                .map(|(definition, value)| klapz_core::settings::SettingUpdate {
                    key: definition.key.to_owned(),
                    value: Some((*value).to_owned()),
                })
                .collect::<Vec<_>>()
        };
        let update = chosen(&[
            (&settings::TONE_MAPPING_ALGORITHM, "hable"),
            (&settings::TONE_MAPPING_RANGE, "pc"),
            (&settings::TONE_MAPPING_DESATURATION, "0.5"),
            (&settings::TONE_MAPPING_PEAK, "10"),
            (&settings::TONE_MAPPING_PARAMETER, "0.3"),
        ]);
        settings::update_settings(
            repository.as_ref(),
            None,
            &update,
            klapz_core::UserId::new(1),
            0,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            streams.tone_mapping().await,
            Some(ToneMapping {
                curve: Curve::Hable,
                range: OutputRange::Full,
                desaturation: 0.5,
                peak: 10.0,
                parameter: Some(0.3),
            })
        );
        let off = chosen(&[(&settings::TONE_MAPPING_ENABLED, "false")]);
        settings::update_settings(
            repository.as_ref(),
            None,
            &off,
            klapz_core::UserId::new(1),
            0,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(streams.tone_mapping().await, None);
    }

    #[tokio::test]
    async fn a_stream_takes_the_tuning_an_owner_chose() {
        let repository = Arc::new(klapz_core::testing::InMemorySettings::default());
        let streams = engine(repository.clone());
        assert_eq!(
            streams.h264_tuning().await,
            H264Tuning {
                preset: H264Preset::Veryfast,
                crf: None
            }
        );

        choose(&repository, settings::H264_PRESET.key, Some("medium")).await;
        choose(&repository, settings::H264_CRF.key, Some("28")).await;
        assert_eq!(
            streams.h264_tuning().await,
            H264Tuning {
                preset: H264Preset::Medium,
                crf: Crf::new(28)
            }
        );

        // Each applies from the next start, and one changes without the other.
        choose(&repository, settings::H264_CRF.key, Some("")).await;
        assert_eq!(
            streams.h264_tuning().await,
            H264Tuning {
                preset: H264Preset::Medium,
                crf: None
            }
        );
        choose(&repository, settings::H264_CRF.key, Some("0")).await;
        choose(&repository, settings::H264_PRESET.key, None).await;
        assert_eq!(
            streams.h264_tuning().await,
            H264Tuning {
                preset: H264Preset::Veryfast,
                crf: Crf::new(0)
            }
        );
    }

    fn address() -> Address<'static> {
        Address::new("s1", ADDRESS)
    }

    /// As the process wrote it for a real file.
    const WRITTEN: &str = r#"<Representation id="0" mimeType="video/mp4" codecs="avc1.64001f" bandwidth="3174670" width="1280">
<Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="256000" audioSamplingRate="48000">
<AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="2" />"#;

    #[test]
    fn reads_the_codecs_the_process_found() {
        assert_eq!(
            representation_attribute(WRITTEN, 0, "codecs"),
            Some("avc1.64001f")
        );
        assert_eq!(
            representation_attribute(WRITTEN, 1, "audioSamplingRate"),
            Some("48000")
        );
        assert_eq!(representation_attribute(WRITTEN, 2, "codecs"), None);
    }

    const COPIED: Picture = Picture {
        video_bandwidth: 4_273_000,
        width: 1920,
        height: 1080,
        copied: true,
    };

    #[test]
    fn writes_the_references_manifest_with_the_secret_on_every_url() {
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 7_200_000,
            segment_seconds: 5,
            pictures: &[COPIED],
            audio_bandwidth: 256_000,
            audio_copied: false,
            written: WRITTEN,
            subtitle: None,
            markers: &[],
            chapters: &[],
            dolby_vision: None,
        });
        assert!(text.contains("type=\"static\""));
        assert!(text.contains("mediaPresentationDuration=\"PT2H0M0S\""));
        assert!(text.contains("maxSegmentDuration=\"PT10S\""));
        assert!(text.contains(
            r#"duration="5" initialization="/streams/s1/$RepresentationID$/header?token=t0""#
        ));
        assert!(text.contains(
            r#"media="/streams/s1/$RepresentationID$/$Number$.m4s?token=t0" startNumber="0""#
        ));
        assert!(text.contains(
            r#"id="0" mimeType="video/mp4" codecs="avc1.64001f" bandwidth="4273000" width="1920" height="1080""#
        ));
        assert!(text.contains(r#"<Representation id="audio" mimeType="audio/mp4""#));
        assert!(text.contains(r#"value="2"/>"#));
    }

    #[test]
    fn a_player_choosing_its_quality_gets_a_representation_per_rung() {
        let encoded = Picture {
            video_bandwidth: 3_419_000,
            width: 1280,
            height: 720,
            copied: false,
        };
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 7_200_000,
            segment_seconds: 5,
            pictures: &[COPIED, encoded],
            audio_bandwidth: 256_000,
            audio_copied: true,
            written: WRITTEN,
            subtitle: None,
            markers: &[],
            chapters: &[],
            dolby_vision: None,
        });
        assert_eq!(text.matches("mimeType=\"video/mp4\"").count(), 2);
        assert!(text.contains(r#"xmlns:klapz="urn:klapz:stream:delivery""#));
        assert!(text.contains(r#"height="1080" klapz:delivery="remux">"#));
        assert!(text.contains(r#"height="720" klapz:delivery="transcode">"#));
        assert!(text.contains(r#"audioSamplingRate="48000" klapz:delivery="remux">"#));
        // The copy's codecs are the process's; an encode's are known before it writes.
        assert!(text.contains(r#"id="0" mimeType="video/mp4" codecs="avc1.64001f""#));
        assert!(text.contains(
            r#"id="1" mimeType="video/mp4" codecs="avc1.640028" bandwidth="3419000" width="1280" height="720""#
        ));
        // In the same adaptation set, one template for both.
        assert_eq!(text.matches("<AdaptationSet").count(), 2);
    }

    #[test]
    fn a_copy_the_transcoder_could_not_name_is_left_out_beside_encodes() {
        // As ffmpeg wrote it for HEVC copied from Matroska before it read hvcC.
        const UNNAMED: &str = r#"<Representation id="0" mimeType="video/mp4" codecs="" bandwidth="19337522" width="3840">
<Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="256000" audioSamplingRate="48000">"#;
        let encoded = Picture {
            video_bandwidth: 7_393_000,
            width: 1920,
            height: 1080,
            copied: false,
        };
        let manifest = |pictures: &[Picture]| {
            dash_manifest(&DashManifest {
                address: &address(),
                duration_ms: 1_552_544,
                segment_seconds: 5,
                pictures,
                audio_bandwidth: 256_000,
                audio_copied: false,
                written: UNNAMED,
                subtitle: None,
                markers: &[],
                chapters: &[],
                dolby_vision: None,
            })
        };
        let text = manifest(&[COPIED, encoded]);
        assert!(!text.contains("klapz:delivery=\"remux\""));
        assert!(!text.contains("codecs=\"\""));
        // The encode keeps its id, which names its segments.
        assert!(
            text.contains(r#"<Representation id="1" mimeType="video/mp4" codecs="avc1.640028""#)
        );
        // A copy alone is all there is to announce.
        assert!(manifest(&[COPIED]).contains(r#"id="0" mimeType="video/mp4" codecs="""#));
    }

    #[test]
    fn a_vp8_copy_is_announced_as_the_webm_the_process_wrote_beside_mp4_encodes() {
        // As klapz-ffmpeg wrote it for VP8 copied from WebM, the audio converted.
        const VP8: &str = r#"<Representation id="0" mimeType="video/webm" codecs="vp8" bandwidth="1002334" width="640" height="360" sar="1:1">
<Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="256000" audioSamplingRate="48000">"#;
        let encoded = Picture {
            video_bandwidth: 300_000,
            width: 480,
            height: 268,
            copied: false,
        };
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 30_000,
            segment_seconds: 5,
            pictures: &[COPIED, encoded],
            audio_bandwidth: 256_000,
            audio_copied: false,
            written: VP8,
            subtitle: None,
            markers: &[],
            chapters: &[],
            dolby_vision: None,
        });
        assert!(text.contains(r#"<Representation id="0" mimeType="video/webm" codecs="vp8""#));
        assert!(
            text.contains(r#"<Representation id="1" mimeType="video/mp4" codecs="avc1.640028""#)
        );
        assert!(text.contains(r#"<Representation id="audio" mimeType="audio/mp4""#));
    }

    #[test]
    fn serves_a_dash_segment_as_the_format_it_was_written_in() {
        let webm = [PathBuf::from("run-0").join("chunk-stream0-00001.webm")];
        let mp4 = [PathBuf::from("run-0").join("chunk-stream1-00001.m4s")];
        assert_eq!(dash_segment_type(&webm), "video/webm");
        assert_eq!(dash_segment_type(&mp4), "video/mp4");
    }

    #[test]
    fn a_text_subtitle_is_an_adaptation_set_of_one_whole_file() {
        let subtitle = TextSubtitle {
            translated: None,
            format: PlayerSubtitleFormat::WebVtt,
            language: Some("fr".to_owned()),
        };
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 7_200_000,
            segment_seconds: 5,
            pictures: &[COPIED],
            audio_bandwidth: 256_000,
            audio_copied: true,
            written: WRITTEN,
            subtitle: Some(&subtitle),
            markers: &[],
            chapters: &[],
            dolby_vision: None,
        });
        assert_eq!(text.matches("<AdaptationSet").count(), 3);
        assert!(
            text.contains(r#"<AdaptationSet contentType="text" mimeType="text/vtt" lang="fr">"#)
        );
        assert!(text.contains("<BaseURL>/streams/s1/subtitles.vtt?token=t0</BaseURL>"));
        // Within the period, after the audio.
        let set = text.find("contentType=\"text\"").unwrap();
        assert!(set > text.find("id=\"audio\"").unwrap());
        assert!(set < text.find("</Period>").unwrap());
        // A language that is no tag is left out of the manifest.
        let odd = TextSubtitle {
            translated: None,
            format: PlayerSubtitleFormat::Ass,
            language: Some("fr\" onload=\"x".to_owned()),
        };
        let text = subtitle_adaptation(&odd, &address());
        assert!(text.contains(r#"mimeType="text/x-ssa">"#), "{text}");
        assert!(!text.contains("lang="));
        let pictures = TextSubtitle {
            translated: None,
            format: PlayerSubtitleFormat::Ttml,
            language: Some("fr".to_owned()),
        };
        let text = subtitle_adaptation(&pictures, &address());
        assert!(text.contains(r#"mimeType="application/ttml+xml" lang="fr">"#));
        assert!(text.contains("<BaseURL>/streams/s1/subtitles.ttml?token=t0</BaseURL>"));
    }

    fn conversion_of(adaptation: Adaptation) -> Conversion {
        let encoded = Picture {
            video_bandwidth: 1_297_000,
            width: 720,
            height: 404,
            copied: false,
        };
        Conversion {
            protocol: Protocol::Hls,
            ladder: Ladder {
                adaptation,
                rungs: vec![
                    StreamPlan {
                        video: VideoAction::Copy,
                        audio: AudioAction::ConvertToAac,
                    };
                    2
                ],
            },
            pictures: vec![COPIED, encoded],
            audio_bandwidth: 256_000,
            duration_ms: 0,
            frame_rate: Some(25.0),
            subtitle: None,
            subtitle_files: Vec::new(),
            media: SubtitleMedia {
                path: String::new(),
                roots: Vec::new(),
                content_hash: None,
            },
            markers: Vec::new(),
            chapters: Vec::new(),
            dolby_vision_codecs: None,
        }
    }

    /// A translator no test reaches: none is set up in their settings.
    #[derive(Debug)]
    struct NoTranslator;

    #[async_trait::async_trait]
    impl klapz_core::translation::SubtitleTranslator for NoTranslator {
        async fn translate(
            &self,
            _config: &klapz_core::translation::TranslationConfig,
            _batch: &klapz_core::translation::BatchRequest<'_>,
        ) -> Result<Vec<String>, klapz_core::translation::TranslationError> {
            Err(klapz_core::translation::TranslationError::NotConfigured)
        }

        async fn models(
            &self,
            _provider: &str,
            _config: Option<&klapz_core::translation::TranslationConfig>,
        ) -> Result<Vec<String>, klapz_core::translation::TranslationError> {
            Ok(Vec::new())
        }
    }

    fn engine(settings: Arc<dyn SettingsRepository>) -> Streams {
        let transcoder = Arc::new(Transcoder::default());
        let translations = Arc::new(Translations::new(
            Arc::clone(&transcoder),
            Arc::new(NoTranslator),
            Arc::clone(&settings),
            None,
        ));
        Streams::new(transcoder, settings, translations)
    }

    #[test]
    fn a_master_playlist_lists_a_variant_per_rung_the_player_chooses_from() {
        let text = master_variants(&conversion_of(Adaptation::Client), &address());
        assert_eq!(
            text,
            "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=4529000,RESOLUTION=1920x1080,FRAME-RATE=25.000000,X-KLAPZ-DELIVERY=REMUX\n\
             /streams/s1/0/index.m3u8?token=t0\n\
             #EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=1553000,RESOLUTION=720x404,FRAME-RATE=25.000000,X-KLAPZ-DELIVERY=TRANSCODE\n\
             /streams/s1/1/index.m3u8?token=t0\n"
        );
        // Moved between by the server, the rungs are one variant.
        let one = master_variants(&conversion_of(Adaptation::Server), &address());
        assert_eq!(one.matches("#EXT-X-STREAM-INF").count(), 1);
        assert!(!one.contains("INDEPENDENT"));
    }

    fn chapters() -> Vec<StreamChapter> {
        vec![
            StreamChapter {
                start_ms: 0,
                end_ms: 433_224,
                title: Some("A Day in a Life".to_owned()),
                titles: Vec::new(),
            },
            StreamChapter {
                start_ms: 433_224,
                end_ms: 1_462_540,
                title: None,
                titles: Vec::new(),
            },
        ]
    }

    #[test]
    fn an_hls_stream_names_its_chapters_as_apple_does() {
        let mut conversion = conversion_of(Adaptation::Fixed);
        conversion.chapters = chapters();
        let text = master_variants(&conversion, &address());
        assert!(text.starts_with(
            "#EXTM3U\n#EXT-X-SESSION-DATA:DATA-ID=\"com.apple.hls.chapters\",\
             URI=\"/streams/s1/chapters.json?token=t0\"\n"
        ));
        // Without chapters, nothing.
        let text = master_variants(&conversion_of(Adaptation::Fixed), &address());
        assert!(!text.contains("SESSION-DATA"));
    }

    #[test]
    fn apples_chapter_document_numbers_and_times_each_chapter_in_seconds() {
        assert_eq!(
            apple_chapter_document(&chapters()),
            serde_json::json!([
                {
                    "chapter": 1,
                    "start-time": 0.0,
                    "duration": 433.224,
                    "titles": [{ "title": "A Day in a Life" }],
                },
                { "chapter": 2, "start-time": 433.224, "duration": 1029.316 },
            ])
        );
        // A title per language the file names it in, its language with it.
        let title = |language: &str, title: &str| klapz_core::chapter::ChapterTitle {
            language: klapz_core::language::LanguageTag::parse(language).unwrap(),
            title: title.to_owned(),
        };
        let named = [StreamChapter {
            start_ms: 0,
            end_ms: 10_000,
            title: Some("Teil 1".to_owned()),
            titles: vec![title("de", "Teil 1"), title("fr-CA", "Partie 1")],
        }];
        assert_eq!(
            apple_chapter_document(&named)[0]["titles"],
            serde_json::json!([
                { "language": "de", "title": "Teil 1" },
                { "language": "fr-CA", "title": "Partie 1" },
            ])
        );
    }

    #[test]
    fn a_dash_stream_signals_each_chapter_by_a_scte35_start_and_end() {
        let chapters = chapters();
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 7_200_000,
            segment_seconds: 5,
            pictures: &[COPIED],
            audio_bandwidth: 256_000,
            audio_copied: true,
            written: WRITTEN,
            subtitle: None,
            chapters: &chapters,
            markers: &[],
            dolby_vision: None,
        });
        let stream = text.find("<EventStream").unwrap();
        // A period lists its events before its adaptation sets.
        assert!(stream > text.find("<Period").unwrap());
        assert!(stream < text.find("<AdaptationSet").unwrap());
        assert!(text.contains(
            r#"<EventStream schemeIdUri="urn:scte:scte35:2013:xml" timescale="1000" xmlns:scte35="http://www.scte.org/schemas/35/2016">"#
        ));
        assert_eq!(text.matches("<Event ").count(), 4);
        assert!(text.contains(r#"<Event presentationTime="0" duration="433224" id="1">"#));
        assert!(text.contains(
            r#"<scte35:SegmentationDescriptor segmentationEventId="1" segmentationTypeId="32" segmentationDuration="38990160"/>"#
        ));
        // The end shares its start's segmentation event, at the time it ends.
        assert!(text.contains(r#"<Event presentationTime="433224" id="2">"#));
        assert!(text.contains(r#"<scte35:SpliceTime ptsTime="38990160"/>"#));
        assert!(text.contains(
            r#"<scte35:SegmentationDescriptor segmentationEventId="1" segmentationTypeId="33"/>"#
        ));
        assert!(text.contains(r#"<Event presentationTime="1462540" id="4">"#));
        assert_eq!(scte35_chapters(&[]), "");
    }

    #[test]
    fn the_playlist_predicts_every_segment_from_the_duration() {
        // Soul: 6_031_568 ms at 10s segments, as captured from the reference.
        let playlist = hls_playlist(
            &Output {
                segments: Vec::new(),
                ended: false,
                total_ms: 6_031_568,
                segment_seconds: 10,
            },
            &address(),
            0,
            &[],
        );
        assert!(playlist.starts_with(
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-MEDIA-SEQUENCE:0\n"
        ));
        assert!(!playlist.contains("EXT-X-VERSION"));
        assert!(!playlist.contains("PLAYLIST-TYPE"));
        assert!(playlist.contains("#EXTINF:10, nodesc\n/streams/s1/0/00000.ts?token=t0\n"));
        assert!(playlist.contains("#EXTINF:10, nodesc\n/streams/s1/0/00602.ts?token=t0\n"));
        assert!(playlist.contains("#EXTINF:2, nodesc\n/streams/s1/0/00603.ts?token=t0\n"));
        assert!(!playlist.contains("00604.ts"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn a_whole_number_of_segments_leaves_no_remainder() {
        let playlist = hls_playlist(
            &Output {
                segments: Vec::new(),
                ended: false,
                total_ms: 30_000,
                segment_seconds: 10,
            },
            &address(),
            2,
            &[],
        );
        assert!(playlist.contains("/streams/s1/2/00002.ts?token=t0\n"));
        assert!(!playlist.contains("00003.ts"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn without_a_duration_the_playlist_lists_what_exists() {
        let output = Output {
            segments: vec![
                Segment {
                    number: 0,
                    seconds: 9.0,
                },
                Segment {
                    number: 1,
                    seconds: 12.5,
                },
            ],
            ended: false,
            total_ms: 0,
            segment_seconds: 10,
        };
        let running = hls_playlist(&output, &address(), 0, &[]);
        assert!(running.contains("#EXT-X-TARGETDURATION:13\n"));
        assert!(running.contains("#EXTINF:9.000000, nodesc\n/streams/s1/0/00000.ts?token=t0\n"));
        assert!(!running.contains("ENDLIST"));
        assert!(hls_playlist(
            &Output {
                ended: true,
                ..output
            },
            &address(),
            0,
            &[]
        )
        .ends_with("#EXT-X-ENDLIST\n"));
    }

    fn marker(
        id: i64,
        kind: MarkerKind,
        start_ms: i64,
        end_ms: Option<i64>,
        is_final: bool,
    ) -> Marker {
        Marker {
            id: klapz_core::MarkerId::new(id),
            item: klapz_core::RatingKey::new(1),
            kind,
            owner: None,
            start_ms,
            end_ms,
            is_final,
            version: Some(1),
            title: None,
            color: None,
        }
    }

    fn markers() -> Vec<Marker> {
        vec![
            marker(7, MarkerKind::Intro, 30_000, Some(90_500), false),
            marker(8, MarkerKind::Credits, 2_442_257, Some(2_467_160), true),
            // A point announces nothing a player could skip.
            marker(9, MarkerKind::Credits, 1_000, None, false),
        ]
    }

    #[test]
    fn a_dash_manifest_announces_each_kind_of_marker_as_an_event_stream() {
        let text = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 2_467_160,
            segment_seconds: 5,
            pictures: &[COPIED],
            audio_bandwidth: 256_000,
            audio_copied: true,
            written: WRITTEN,
            subtitle: None,
            markers: &markers(),
            chapters: &[],
            dolby_vision: None,
        });
        assert!(text.contains(r#"xmlns:marker="urn:klapz:marker""#));
        assert!(text.contains(
            "\t\t<EventStream schemeIdUri=\"urn:klapz:marker\" value=\"intro\" timescale=\"1000\">\n\
             \t\t\t<Event id=\"7\" presentationTime=\"30000\" duration=\"60500\"/>\n\
             \t\t</EventStream>\n"
        ));
        assert!(text.contains(
            "\t\t<EventStream schemeIdUri=\"urn:klapz:marker\" value=\"credits\" timescale=\"1000\">\n\
             \t\t\t<Event id=\"8\" presentationTime=\"2442257\" duration=\"24903\" marker:final=\"true\"/>\n\
             \t\t</EventStream>\n\
             \t\t<AdaptationSet"
        ));
        // Before the adaptation sets, as the schema orders a period's children.
        assert!(text.find("<EventStream") < text.find("<AdaptationSet"));
        assert_eq!(text.matches("<Event ").count(), 2);
        let without = dash_manifest(&DashManifest {
            address: &address(),
            duration_ms: 2_467_160,
            segment_seconds: 5,
            pictures: &[COPIED],
            audio_bandwidth: 256_000,
            audio_copied: true,
            written: WRITTEN,
            subtitle: None,
            markers: &[],
            chapters: &[],
            dolby_vision: None,
        });
        assert!(!without.contains("EventStream"));
    }

    #[test]
    fn an_hls_rendition_dates_its_markers_from_the_epoch_at_the_media_start() {
        let playlist = hls_playlist(
            &Output {
                segments: Vec::new(),
                ended: false,
                total_ms: 2_467_160,
                segment_seconds: 10,
            },
            &address(),
            0,
            &markers(),
        );
        assert!(playlist.starts_with(
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00.000Z\n\
             #EXT-X-DATERANGE:ID=\"marker-7\",CLASS=\"urn:klapz:marker\",\
             START-DATE=\"1970-01-01T00:00:30.000Z\",DURATION=60.500,X-KIND=\"intro\"\n\
             #EXT-X-DATERANGE:ID=\"marker-8\",CLASS=\"urn:klapz:marker\",\
             START-DATE=\"1970-01-01T00:40:42.257Z\",DURATION=24.903,X-KIND=\"credits\",X-FINAL=\"YES\"\n\
             #EXTINF:10, nodesc\n"
        ), "{playlist}");
        assert_eq!(epoch_date(90_061_001), "1970-01-02T01:01:01.001Z");
    }

    #[test]
    fn reads_what_a_renditions_address_names() {
        assert_eq!(numbered("00012.ts", ".ts"), Some(12));
        assert_eq!(numbered("12.m4s", ".m4s"), Some(12));
        assert_eq!(numbered("12.m4s", ".ts"), None);
        assert_eq!(numbered("-1.m4s", ".m4s"), None);
        assert_eq!(numbered("header", ".m4s"), None);
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("klapz-streams-test-{name}-{}", std::process::id()));
            std::fs::create_dir_all(path.join("movies")).unwrap();
            std::fs::write(path.join("movies").join("film.mkv"), b"the film").unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn order(scratch: &Scratch) -> StreamOrder {
        let track = |codec: &str| StreamTrack {
            position: 0,
            codec: codec.to_owned(),
            language: None,
            bitrate: Some(256_000),
            teletext_page: None,
            translation: None,
        };
        StreamOrder {
            key: "u1~k".to_owned(),
            playback: None,
            source: klapz_core::stream::StreamSource {
                path: scratch
                    .0
                    .join("movies")
                    .join("film.mkv")
                    .display()
                    .to_string(),
                roots: vec![scratch.0.join("movies").display().to_string()],
                width: Some(1920),
                height: Some(1080),
                bitrate: Some(8_000_000),
                frame_rate: None,
                duration_ms: Some(1000),
                dynamic_range: DynamicRange::Sdr,
                dolby_vision: None,
                content_hash: None,
                video: track("h264"),
                audio: track("aac"),
                subtitles: Vec::new(),
            },
            delivery: Delivery::Original,
            limits: klapz_core::stream::StreamLimits::default(),
            subtitle: None,
            subtitle_formats: Vec::new(),
            position_ms: 0,
            markers: Vec::new(),
            chapters: Vec::new(),
            asked_at: Instant::now(),
        }
    }

    #[test]
    fn a_dolby_vision_copy_is_announced_by_its_profile_and_level() {
        // Under profile 5's `dvh1` sample entry the transcoder names nothing; under profile 8's
        // `hvc1` it names the base layer.
        const PROFILE_5: &str = r#"<Representation id="0" mimeType="video/mp4" codecs="" bandwidth="19337522" width="3840">
<Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="256000" audioSamplingRate="48000">"#;
        const PROFILE_8: &str = r#"<Representation id="0" mimeType="video/mp4" codecs="hvc1.2.4.L153.90" bandwidth="19337522" width="3840">
<Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="256000" audioSamplingRate="48000">"#;
        let manifest = |written, profile| {
            dash_manifest(&DashManifest {
                address: &address(),
                duration_ms: 1_552_544,
                segment_seconds: 5,
                pictures: &[COPIED],
                audio_bandwidth: 256_000,
                audio_copied: false,
                written,
                subtitle: None,
                markers: &[],
                chapters: &[],
                dolby_vision: Some(&dolby_vision_codecs(DolbyVisionSignal {
                    profile,
                    level: 6,
                })),
            })
        };
        assert!(
            manifest(PROFILE_5, 5).contains(r#"id="0" mimeType="video/mp4" codecs="dvh1.05.06""#)
        );
        assert!(
            manifest(PROFILE_8, 8).contains(r#"id="0" mimeType="video/mp4" codecs="dvh1.08.06""#)
        );
    }

    #[test]
    fn a_player_decoding_the_sources_dolby_vision_keeps_the_copy() {
        let scratch = Scratch::new("dolby-vision-limits");
        let mut asked = order(&scratch);
        asked.source.dolby_vision = Some(DolbyVisionSignal {
            profile: 5,
            level: 6,
        });
        asked.delivery = Delivery::Converted(StreamProtocol::Dash);
        asked.limits.dolby_vision_profiles = vec![8];
        assert!(ladder_limits(&asked, true).tone_map, "profile 8 is not 5");
        asked.delivery = Delivery::Converted(StreamProtocol::Hls);
        asked.limits.dolby_vision_profiles = vec![5, 8];
        assert!(ladder_limits(&asked, true).tone_map, "kept over DASH alone");
        asked.delivery = Delivery::Converted(StreamProtocol::Dash);
        assert!(!ladder_limits(&asked, true).tone_map);
    }

    #[test]
    fn an_hdr_player_keeps_the_copy_while_encodes_are_tone_mapped() {
        let scratch = Scratch::new("hdr-player-limits");
        let mut asked = order(&scratch);
        assert!(
            ladder_limits(&asked, true).tone_map,
            "an SDR player never takes HDR copied"
        );
        asked.limits.hdr = true;
        assert!(
            !ladder_limits(&asked, true).tone_map,
            "an HDR player still takes the video copied as it is"
        );
        assert!(!ladder_limits(&asked, false).tone_map);
    }

    #[test]
    fn every_subtitle_the_player_reads_is_served_beside_a_conversion() {
        let scratch = Scratch::new("served-subtitles");
        let mut asked = order(&scratch);
        let subtitle = |position, codec: &str| StreamTrack {
            position,
            codec: codec.to_owned(),
            language: None,
            bitrate: None,
            teletext_page: None,
            translation: None,
        };
        asked.source.subtitles = vec![
            subtitle(3, "ass"),
            subtitle(4, "subrip"),
            subtitle(5, "hdmv_pgs_subtitle"),
            subtitle(6, "dvb_teletext"),
        ];
        asked.subtitle_formats = vec![
            PlayerSubtitleFormat::WebVtt,
            PlayerSubtitleFormat::Ass,
            PlayerSubtitleFormat::Ttml,
        ];
        let mut conversion = conversion_of(Adaptation::Client);
        conversion.subtitle_files = served_subtitles(&asked);
        let files = conversion.subtitle_files("s1", "t0");
        let described: Vec<_> = files
            .iter()
            .map(|file| (file.url.as_str(), file.format, file.decision))
            .collect();
        assert_eq!(
            described,
            [
                (
                    "/streams/s1/subtitles/3.ass?token=t0",
                    PlayerSubtitleFormat::Ass,
                    StreamDecision::Copy
                ),
                (
                    "/streams/s1/subtitles/4.vtt?token=t0",
                    PlayerSubtitleFormat::WebVtt,
                    StreamDecision::Transcode
                ),
                (
                    "/streams/s1/subtitles/5.ttml?token=t0",
                    PlayerSubtitleFormat::Ttml,
                    StreamDecision::Transcode
                ),
                // Teletext's subtitles decode into text, in the player's first text format.
                (
                    "/streams/s1/subtitles/6.vtt?token=t0",
                    PlayerSubtitleFormat::WebVtt,
                    StreamDecision::Transcode
                ),
            ]
        );
    }

    async fn fetch(app: Router, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = app
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    fn routes(streams: &Arc<Streams>, sessions: &Arc<InMemoryPlayback>) -> Sessions {
        Sessions {
            streams: Arc::clone(streams),
            playback: Arc::clone(sessions) as Arc<dyn PlaybackRepository>,
            locks: Arc::default(),
        }
    }

    fn recorded(key: &str) -> NewPlaybackSession {
        NewPlaybackSession {
            key: key.to_owned(),
            user: klapz_core::UserId::new(1),
            playback_id: None,
            item: klapz_core::RatingKey::new(1),
            part: klapz_core::PartId::new(1),
            client: None,
            product: None,
            video: StreamDecision::Copy,
            audio: StreamDecision::Copy,
            position_ms: 0,
            output: PlaybackOutput::default(),
        }
    }

    /// As if the stream's last sign of life were older than the interval.
    fn age_touches(streams: &Streams) {
        for entry in streams.entries().values_mut() {
            entry.touched_at = Instant::now().checked_sub(TOUCH_INTERVAL).unwrap();
        }
    }

    #[tokio::test]
    async fn a_segment_past_the_end_of_the_media_is_answered_empty() {
        let response = served(Vec::new(), "video/mp4", Request::new(Body::empty())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "0");
        let reported = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&reported);
        let response = measured(response, move |_| flag.store(true, Ordering::Release));
        assert!(to_bytes(response.into_body(), 16).await.unwrap().is_empty());
        assert!(!reported.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_file_played_as_it_is_opens_with_its_secret_only() {
        let scratch = Scratch::new("original");
        let streams = Arc::new(engine(Arc::new(
            klapz_core::testing::InMemorySettings::default(),
        )));
        let started = streams.start(order(&scratch)).await.unwrap();
        assert!(started.url.starts_with("/streams/"));
        assert_eq!(started.video, StreamDecision::Copy);

        let app = router(routes(&streams, &Arc::default()));
        let (status, body) = fetch(app.clone(), &started.url).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"the film");

        let (path, _) = started.url.split_once('?').unwrap();
        assert_eq!(fetch(app.clone(), path).await.0, StatusCode::NOT_FOUND);
        let wrong = format!("{path}?token=0000");
        assert_eq!(fetch(app.clone(), &wrong).await.0, StatusCode::NOT_FOUND);

        assert!(streams.stop("u1~k"));
        assert_eq!(fetch(app, &started.url).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reading_a_stream_keeps_its_session_alive_at_most_every_interval() {
        let scratch = Scratch::new("keep-alive");
        let streams = Arc::new(engine(Arc::new(
            klapz_core::testing::InMemorySettings::default(),
        )));
        let sessions = Arc::new(InMemoryPlayback::default());
        let started = streams.start(order(&scratch)).await.unwrap();
        let first = sessions.start(recorded("u1~k"), 0).await.unwrap();
        let app = router(routes(&streams, &sessions));

        // Within the interval, a read writes nothing.
        assert_eq!(fetch(app.clone(), &started.url).await.0, StatusCode::OK);
        let now = klapz_core::now_epoch();
        assert!(sessions.session(first.id, now).await.unwrap().is_none());

        // The session expired meanwhile: a due read finds it gone and stops the stream.
        age_touches(&streams);
        assert_eq!(
            fetch(app.clone(), &started.url).await.0,
            StatusCode::NOT_FOUND
        );
        assert!(!streams.touch("u1~k"));

        let started = streams.start(order(&scratch)).await.unwrap();
        let live = sessions.start(recorded("u1~k"), now).await.unwrap();
        age_touches(&streams);
        assert_eq!(fetch(app, &started.url).await.0, StatusCode::OK);
        let touched = sessions.session(live.id, now).await.unwrap().unwrap();
        assert!(touched.updated_at >= now);
    }

    #[tokio::test]
    async fn a_terminated_session_takes_its_stream_down_at_the_next_due_read() {
        let scratch = Scratch::new("terminated");
        let streams = Arc::new(engine(Arc::new(
            klapz_core::testing::InMemorySettings::default(),
        )));
        let sessions = Arc::new(InMemoryPlayback::default());
        let started = streams.start(order(&scratch)).await.unwrap();
        let now = klapz_core::now_epoch();
        sessions.start(recorded("u1~k"), now).await.unwrap();
        // Marked terminated without the stream being reached.
        sessions.terminate("u1~k", None, now).await.unwrap();
        age_touches(&streams);
        let app = router(routes(&streams, &sessions));
        assert_eq!(fetch(app, &started.url).await.0, StatusCode::NOT_FOUND);
        assert!(streams.entries().is_empty());
    }

    #[tokio::test]
    async fn a_file_is_never_idle_by_itself() {
        let scratch = Scratch::new("never-idle");
        let streams = engine(Arc::new(klapz_core::testing::InMemorySettings::default()));
        streams.start(order(&scratch)).await.unwrap();
        assert!(streams.idle().is_empty());
        assert!(!streams.stop_if_idle("u1~k"));
        assert!(streams.touch("u1~k"));
        streams.stop_all().await;
        assert!(!streams.touch("u1~k"));
    }

    #[tokio::test]
    async fn a_file_outside_its_library_is_not_streamed() {
        let scratch = Scratch::new("outside");
        let streams = engine(Arc::new(klapz_core::testing::InMemorySettings::default()));
        let mut order = order(&scratch);
        order.source.roots = vec![scratch.0.join("elsewhere").display().to_string()];
        assert!(matches!(
            streams.start(order).await,
            Err(StreamError::Engine(_))
        ));
    }

    #[tokio::test]
    async fn a_segment_made_of_pieces_is_sent_whole_in_order() {
        let scratch = Scratch::new("pieces");
        let first = scratch.0.join("a.m4s");
        let second = scratch.0.join("b.m4s");
        std::fs::write(&first, b"first ").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let response = serve_pieces(vec![first, second], "video/mp4").await;
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "12");
        let body = to_bytes(response.into_body(), 1 << 10).await.unwrap();
        assert_eq!(&body[..], b"first second");
    }

    #[tokio::test]
    async fn a_measured_send_reports_its_bytes_once_whole() {
        let reported = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&reported);
        let response = measured(
            Response::new(Body::from(vec![0_u8; 1000])),
            move |delivery| *sink.lock().unwrap() = Some(delivery.bytes),
        );
        assert_eq!(*reported.lock().unwrap(), None);
        to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(*reported.lock().unwrap(), Some(1000));
    }
}
