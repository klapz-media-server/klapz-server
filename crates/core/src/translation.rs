//! Subtitles translated by a language model, offered as tracks of their own.
//!
//! An owner switches translation on, names the languages it may produce and the provider that
//! does it, with the provider's key (`subtitles.translation.*` settings). Every file holding a
//! complete text subtitle then lists one more subtitle track per language: a translation of
//! that subtitle, made the first time a player reads it and kept beside the file's extracted
//! subtitles from then on. Pictures (PGS, DVD, DVB) are never a source: there is no text to
//! translate.
//!
//! A translated track is not stored: its id is derived from its file and its language, so that
//! choosing it, naming it to a stream or reading it needs no row.

use std::ops::Range;

use crate::ids::{PartId, StreamId};
use crate::metadata::{MediaStream, StreamKind, TrackTraits};

/// A language subtitles may be translated into.
#[derive(Debug, PartialEq, Eq)]
pub struct TranslationLanguage {
    /// ISO 639-1, as an owner names it in the settings: `fr`.
    pub code: &'static str,
    /// ISO 639-2/T, as tracks carry their language: `fra`.
    pub track_code: &'static str,
    /// In English, as the model is told.
    pub name: &'static str,
}

const fn language(
    code: &'static str,
    track_code: &'static str,
    name: &'static str,
) -> TranslationLanguage {
    TranslationLanguage {
        code,
        track_code,
        name,
    }
}

/// The languages translation produces. A language's position is part of its tracks' ids, so
/// this list is only ever appended to.
pub static LANGUAGES: &[TranslationLanguage] = &[
    language("en", "eng", "English"),
    language("fr", "fra", "French"),
    language("es", "spa", "Spanish"),
    language("de", "deu", "German"),
    language("it", "ita", "Italian"),
    language("pt", "por", "Portuguese"),
    language("nl", "nld", "Dutch"),
    language("pl", "pol", "Polish"),
    language("ru", "rus", "Russian"),
    language("uk", "ukr", "Ukrainian"),
    language("cs", "ces", "Czech"),
    language("sk", "slk", "Slovak"),
    language("hu", "hun", "Hungarian"),
    language("ro", "ron", "Romanian"),
    language("bg", "bul", "Bulgarian"),
    language("el", "ell", "Greek"),
    language("tr", "tur", "Turkish"),
    language("sv", "swe", "Swedish"),
    language("da", "dan", "Danish"),
    language("no", "nor", "Norwegian"),
    language("fi", "fin", "Finnish"),
    language("et", "est", "Estonian"),
    language("lv", "lav", "Latvian"),
    language("lt", "lit", "Lithuanian"),
    language("sl", "slv", "Slovenian"),
    language("hr", "hrv", "Croatian"),
    language("sr", "srp", "Serbian"),
    language("ca", "cat", "Catalan"),
    language("eu", "eus", "Basque"),
    language("gl", "glg", "Galician"),
    language("ar", "ara", "Arabic"),
    language("he", "heb", "Hebrew"),
    language("fa", "fas", "Persian"),
    language("hi", "hin", "Hindi"),
    language("bn", "ben", "Bengali"),
    language("ta", "tam", "Tamil"),
    language("th", "tha", "Thai"),
    language("vi", "vie", "Vietnamese"),
    language("id", "ind", "Indonesian"),
    language("ms", "msa", "Malay"),
    language("zh", "zho", "Chinese"),
    language("ja", "jpn", "Japanese"),
    language("ko", "kor", "Korean"),
];

/// The language an owner names by its ISO 639-1 code.
pub fn language_of_code(code: &str) -> Option<&'static TranslationLanguage> {
    LANGUAGES.iter().find(|language| language.code == code)
}

/// The language of a track, which carries ISO 639-2 (`fra`, or the bibliographic `fre`) and
/// sometimes ISO 639-1.
fn language_of_track(language: &str) -> Option<&'static TranslationLanguage> {
    const BIBLIOGRAPHIC: [(&str, &str); 10] = [
        ("fre", "fra"),
        ("ger", "deu"),
        ("dut", "nld"),
        ("cze", "ces"),
        ("slo", "slk"),
        ("rum", "ron"),
        ("gre", "ell"),
        ("per", "fas"),
        ("chi", "zho"),
        ("may", "msa"),
    ];
    let lower = language.to_ascii_lowercase();
    let base = lower.split(['-', '_']).next().unwrap_or_default();
    let terminology = BIBLIOGRAPHIC
        .iter()
        .find(|(bibliographic, _)| *bibliographic == base)
        .map_or(base, |(_, terminology)| terminology);
    LANGUAGES
        .iter()
        .find(|known| known.track_code == terminology || known.code == terminology)
}

/// The services a translation can be asked of, as the settings name them.
pub const PROVIDERS: &[&str] = &[
    "anthropic",
    "cohere",
    "deepseek",
    "fireworks",
    "gemini",
    "groq",
    "mistral",
    "ollama",
    "openai",
    "openrouter",
    "together",
    "xai",
];

/// What a translation is asked of, as the owner set it.
#[derive(Clone, PartialEq, Eq)]
pub struct TranslationConfig {
    pub languages: Vec<&'static TranslationLanguage>,
    /// One of [`PROVIDERS`].
    pub provider: String,
    pub model: String,
    pub api_key: String,
    /// Where the provider is reached instead of its own address: a local Ollama, a gateway
    /// speaking its protocol.
    pub endpoint: Option<String>,
}

impl std::fmt::Debug for TranslationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranslationConfig")
            .field("languages", &self.languages)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// What makes a track a translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Translation {
    pub language: &'static TranslationLanguage,
    /// The subtitle translated, a track of the same file.
    pub source: StreamId,
}

/// Where translated tracks' ids start: far past any stored track's, and below 2^53, so that a
/// client reading Plex's JSON numbers as doubles keeps them exact.
const TRANSLATED_IDS: i64 = 1 << 48;

/// Where translated tracks' positions start, past any file's own: a Jellyfin client names a
/// subtitle by position.
const TRANSLATED_POSITIONS: i32 = 100_000;

/// How many languages a file's translated ids leave room for.
const LANGUAGE_SLOTS: i64 = 512;

/// The id of `file`'s track translated into the language at `slot` of [`LANGUAGES`].
fn translated_id(file: PartId, slot: usize) -> StreamId {
    let slot = i64::try_from(slot).unwrap_or(LANGUAGE_SLOTS - 1);
    StreamId::new(TRANSLATED_IDS + file.get() * LANGUAGE_SLOTS + slot)
}

/// The file and language a translated track's id names; `None` for a stored track's id.
pub fn translated_track(id: StreamId) -> Option<(PartId, &'static TranslationLanguage)> {
    let offset = id.get().checked_sub(TRANSLATED_IDS)?;
    let file = PartId::new(offset / LANGUAGE_SLOTS);
    let slot = usize::try_from(offset % LANGUAGE_SLOTS).ok()?;
    LANGUAGES.get(slot).map(|language| (file, language))
}

/// Codecs whose subtitles are text, extracted as such: teletext's too, decoded from its page.
fn is_text_codec(codec: &str) -> bool {
    matches!(
        codec,
        "srt" | "subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "vtt" | "text" | "dvb_teletext"
    )
}

/// Whether a track is text a translation can start from: a whole subtitle, not one for the
/// hearing impaired (its sound descriptions would be translated as lines) nor one that only
/// translates foreign speech.
fn is_complete_text(stream: &MediaStream) -> bool {
    let codec = stream
        .subtitle
        .as_ref()
        .and_then(|subtitle| subtitle.format.as_deref())
        .or(stream.codec.as_deref())
        .unwrap_or_default();
    stream.kind == StreamKind::Subtitle
        && stream.translation.is_none()
        && !stream.is_forced
        && !stream.traits.hearing_impaired
        && !stream
            .subtitle
            .as_ref()
            .is_some_and(|subtitle| subtitle.embedded_in_video)
        && is_text_codec(codec)
}

/// The subtitle a file's translations are made from: of its complete text subtitles, the one in
/// the language of the work as its audio states it, else English, else the first.
pub fn source_track(streams: &[MediaStream]) -> Option<&MediaStream> {
    let candidates = || streams.iter().filter(|stream| is_complete_text(stream));
    let spoken = streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Audio)
        .find(|stream| stream.traits.original)
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream.kind == StreamKind::Audio && stream.is_default)
        })
        .and_then(|audio| audio.language.as_deref())
        .and_then(language_of_track);
    let in_language = |language: &'static TranslationLanguage| {
        candidates().find(|stream| {
            stream
                .language
                .as_deref()
                .and_then(language_of_track)
                .is_some_and(|own| own == language)
        })
    };
    spoken
        .and_then(in_language)
        .or_else(|| in_language(&LANGUAGES[0]))
        .or_else(|| candidates().next())
}

/// The language a source subtitle is in, when it is one translation knows.
pub fn source_language(source: &MediaStream) -> Option<&'static TranslationLanguage> {
    source.language.as_deref().and_then(language_of_track)
}

/// A translated track of `source`'s file, as every surface lists it.
fn translated_stream(
    source: &MediaStream,
    slot: usize,
    language: &'static TranslationLanguage,
) -> MediaStream {
    MediaStream {
        id: translated_id(source.file_id, slot),
        file_id: source.file_id,
        kind: StreamKind::Subtitle,
        position: TRANSLATED_POSITIONS + i32::try_from(slot).unwrap_or(i32::MAX - 1),
        codec: Some("srt".to_owned()),
        language: Some(language.track_code.to_owned()),
        channels: None,
        bitrate: None,
        is_default: false,
        is_forced: false,
        external_path: None,
        title: None,
        stream_identifier: None,
        profile: None,
        bit_depth: None,
        traits: TrackTraits::default(),
        video: None,
        audio: None,
        subtitle: None,
        required_bandwidths: Vec::new(),
        stated: crate::metadata::StatedTrack::default(),
        translation: Some(Translation {
            language,
            source: source.id,
        }),
    }
}

/// `streams` — the tracks of one or more files, each file's together — with every file's
/// translated tracks after its own: one per language of `languages` its source subtitle is not
/// already in.
pub fn with_translations(
    mut streams: Vec<MediaStream>,
    languages: &[&'static TranslationLanguage],
) -> Vec<MediaStream> {
    if languages.is_empty() {
        return streams;
    }
    let mut files: Vec<PartId> = Vec::new();
    for stream in &streams {
        if !files.contains(&stream.file_id) {
            files.push(stream.file_id);
        }
    }
    let mut translated = Vec::new();
    for file in files {
        let own: Vec<MediaStream> = streams
            .iter()
            .filter(|stream| stream.file_id == file)
            .cloned()
            .collect();
        let Some(source) = source_track(&own) else {
            continue;
        };
        let from = source_language(source);
        for language in languages {
            if from == Some(*language) {
                continue;
            }
            let Some(slot) = LANGUAGES.iter().position(|known| known == *language) else {
                continue;
            };
            translated.push(translated_stream(source, slot, language));
        }
    }
    streams.extend(translated);
    // A file's translations follow its own tracks, wherever the file sits in the list.
    streams.sort_by_key(|stream| stream.file_id);
    streams
}

/// One subtitle shown between two instants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ms: i64,
    pub end_ms: i64,
    /// Lines joined by `\n`, with the inline markup `SubRip` carries (`<i>`, `<b>`, `{\an8}`).
    pub text: String,
}

/// The cues of a `SubRip` document, as the extraction writes one. A block whose timing cannot
/// be read is skipped rather than failing the whole: a translation of the rest is worth more.
pub fn parse_srt(text: &str) -> Vec<Cue> {
    let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n") {
        let mut lines = block.lines().skip_while(|line| line.trim().is_empty());
        let mut timing = lines.next().unwrap_or_default();
        if !timing.contains("-->") {
            // The counter line.
            timing = lines.next().unwrap_or_default();
        }
        let Some((start, end)) = timing.split_once("-->") else {
            continue;
        };
        let (Some(start_ms), Some(end_ms)) = (srt_time(start), srt_time(end)) else {
            continue;
        };
        let body: Vec<&str> = lines.collect();
        let text = body.join("\n").trim_end().to_owned();
        if !text.is_empty() {
            cues.push(Cue {
                start_ms,
                end_ms,
                text,
            });
        }
    }
    cues
}

/// `00:01:02,345`, or with a dot, and whatever follows on the line (positions).
fn srt_time(value: &str) -> Option<i64> {
    let value = value.split_whitespace().next()?;
    let (clock, millis) = value.split_once([',', '.']).unwrap_or((value, "0"));
    let mut parts = clock.split(':').rev();
    let seconds: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next().map_or(Ok(0), str::parse).ok()?;
    let hours: i64 = parts.next().map_or(Ok(0), str::parse).ok()?;
    let digits: String = millis.chars().take(3).collect();
    let millis: i64 = format!("{digits:0<3}").parse().ok()?;
    Some(((hours * 60 + minutes) * 60 + seconds) * 1000 + millis)
}

fn clock(ms: i64, separator: char) -> String {
    let ms = ms.max(0);
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// A format translated cues are written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CueFormat {
    Srt,
    WebVtt,
    Ass,
}

impl CueFormat {
    /// What a document of cues starts with.
    pub fn header(self) -> String {
        match self {
            Self::Srt => String::new(),
            Self::WebVtt => "WEBVTT\n\n".to_owned(),
            Self::Ass => concat!(
                "[Script Info]\nScriptType: v4.00+\nPlayResX: 384\nPlayResY: 288\n",
                "ScaledBorderAndShadow: yes\n\n[V4+ Styles]\n",
                "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, ",
                "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, ",
                "BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
                "Style: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,0\n\n",
                "[Events]\n",
                "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            )
            .to_owned(),
        }
    }

    /// The cue numbered `number` (from 1) of a document, written in this format.
    pub fn cue(self, number: usize, cue: &Cue) -> String {
        match self {
            Self::Srt => format!(
                "{number}\n{} --> {}\n{}\n\n",
                clock(cue.start_ms, ','),
                clock(cue.end_ms, ','),
                cue.text
            ),
            Self::WebVtt => format!(
                "{} --> {}\n{}\n\n",
                clock(cue.start_ms, '.'),
                clock(cue.end_ms, '.'),
                strip_ass_overrides(&cue.text)
            ),
            Self::Ass => format!(
                "Dialogue: 0,{},{},Default,,0,0,0,,{}\n",
                ass_clock(cue.start_ms),
                ass_clock(cue.end_ms),
                ass_text(&cue.text)
            ),
        }
    }

    /// A whole document.
    pub fn document(self, cues: &[Cue]) -> String {
        let mut document = self.header();
        for (number, cue) in cues.iter().enumerate() {
            document.push_str(&self.cue(number + 1, cue));
        }
        document
    }
}

/// `0:01:02.34`: ASS counts hundredths.
fn ass_clock(ms: i64) -> String {
    let ms = ms.max(0);
    format!(
        "{}:{:02}:{:02}.{:02}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000 / 10
    )
}

/// `SubRip`'s markup in ASS's: lines joined by `\N`, italics and bold as overrides.
fn ass_text(text: &str) -> String {
    text.replace('\n', "\\N")
        .replace("<i>", "{\\i1}")
        .replace("</i>", "{\\i0}")
        .replace("<b>", "{\\b1}")
        .replace("</b>", "{\\b0}")
}

/// The `{\an8}` overrides `SubRip` borrows from ASS, which a `WebVTT` player would show as text.
fn strip_ass_overrides(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{\\") {
        kept.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            rest = &rest[start..];
            break;
        };
        rest = &rest[start + end + 1..];
    }
    kept.push_str(rest);
    kept
}

/// The most cues one request to the model holds, and the most characters: enough context for
/// the model to keep names and tone, little enough that a film's batches run side by side and
/// the first ones come back in seconds.
const BATCH_CUES: usize = 60;
const BATCH_CHARACTERS: usize = 4_000;

/// The cues sent together, in order.
pub fn batches(cues: &[Cue]) -> Vec<Range<usize>> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut characters = 0;
    for (index, cue) in cues.iter().enumerate() {
        let full = index - start >= BATCH_CUES
            || (characters + cue.text.len() > BATCH_CHARACTERS && index > start);
        if full {
            batches.push(start..index);
            start = index;
            characters = 0;
        }
        characters += cue.text.len();
    }
    if start < cues.len() {
        batches.push(start..cues.len());
    }
    batches
}

/// One batch of lines to translate.
#[derive(Debug, Clone)]
pub struct BatchRequest<'a> {
    pub from: Option<&'static TranslationLanguage>,
    pub to: &'static TranslationLanguage,
    /// Each cue's text, markup kept.
    pub lines: &'a [String],
    /// The work the subtitle belongs to, `Title (2010)`: names and register follow it.
    pub work: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum TranslationError {
    #[error("subtitle translation is not set up")]
    NotConfigured,
    #[error("no provider named {0}")]
    UnknownProvider(String),
    #[error("the provider refused the request: {0}")]
    Provider(String),
    /// The model answered, but not one line per line asked: the batch is asked again.
    #[error("the model answered {answered} lines for {asked}")]
    LineCount { asked: usize, answered: usize },
}

/// Translates text: a language model behind a provider's API.
#[async_trait::async_trait]
pub trait SubtitleTranslator: Send + Sync + std::fmt::Debug {
    /// Each line of `batch` translated, in order, one for one.
    ///
    /// # Errors
    ///
    /// The provider's refusal, or an answer that does not hold one line per line.
    async fn translate(
        &self,
        config: &TranslationConfig,
        batch: &BatchRequest<'_>,
    ) -> Result<Vec<String>, TranslationError>;

    /// The models `provider` offers, as its API lists them, the key and endpoint of `config`
    /// used when it is the provider set up.
    ///
    /// # Errors
    ///
    /// An unknown provider, or its refusal to list them.
    async fn models(
        &self,
        provider: &str,
        config: Option<&TranslationConfig>,
    ) -> Result<Vec<String>, TranslationError>;
}

/// What translation is asked of, as the owners set it up; `None` until it can run: switched on,
/// with a language, a model, and a key unless the provider is a local Ollama.
///
/// # Errors
///
/// When storage fails.
pub async fn config(
    repository: &dyn crate::settings::SettingsRepository,
    cipher: Option<&crate::settings::SettingsCipher>,
) -> Result<Option<TranslationConfig>, crate::settings::SettingsError> {
    use crate::settings::{self, Setting, SettingDefinition};

    let listed = settings::settings(repository, Some("subtitles.translation")).await?;
    let setting = |definition: &SettingDefinition| {
        listed
            .iter()
            .find(|setting| setting.definition.key == definition.key)
    };
    let value = |definition: &SettingDefinition| {
        setting(definition).map_or_else(|| definition.default.to_owned(), Setting::value)
    };
    if value(&settings::TRANSLATION_ENABLED) != "true" {
        return Ok(None);
    }
    let languages: Vec<&'static TranslationLanguage> = value(&settings::TRANSLATION_LANGUAGES)
        .split(',')
        .filter_map(language_of_code)
        .collect();
    let model = value(&settings::TRANSLATION_MODEL);
    let provider = value(&settings::TRANSLATION_PROVIDER);
    let api_key = setting(&settings::TRANSLATION_API_KEY)
        .and_then(|setting| setting.secret(cipher))
        .unwrap_or_default();
    if languages.is_empty() || model.is_empty() || (api_key.is_empty() && provider != "ollama") {
        return Ok(None);
    }
    let endpoint = value(&settings::TRANSLATION_ENDPOINT);
    Ok(Some(TranslationConfig {
        languages,
        provider,
        model,
        api_key,
        endpoint: (!endpoint.is_empty()).then_some(endpoint),
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::metadata::SubtitleAnalysis;

    fn stream(id: i64, kind: StreamKind, codec: &str, language: &str) -> MediaStream {
        MediaStream {
            id: StreamId::new(id),
            file_id: PartId::new(7),
            kind,
            position: i32::try_from(id).unwrap(),
            codec: Some(codec.to_owned()),
            language: Some(language.to_owned()),
            channels: None,
            bitrate: None,
            is_default: false,
            is_forced: false,
            external_path: None,
            title: None,
            stream_identifier: None,
            profile: None,
            bit_depth: None,
            traits: TrackTraits::default(),
            video: None,
            audio: None,
            subtitle: None,
            required_bandwidths: Vec::new(),
            stated: crate::metadata::StatedTrack::default(),
            translation: None,
        }
    }

    #[test]
    fn a_translated_id_names_its_file_and_language_back() {
        let french = language_of_code("fr").unwrap();
        let slot = LANGUAGES.iter().position(|known| known == french).unwrap();
        let id = translated_id(PartId::new(123_456), slot);
        assert!(id.get() < 1 << 53);
        assert_eq!(translated_track(id), Some((PartId::new(123_456), french)));
        assert_eq!(translated_track(StreamId::new(42)), None);
    }

    #[test]
    fn tracks_name_their_language_in_either_iso_639_2_form() {
        assert_eq!(language_of_track("fre").unwrap().code, "fr");
        assert_eq!(language_of_track("fra").unwrap().code, "fr");
        assert_eq!(language_of_track("pt-BR").unwrap().code, "pt");
        assert!(language_of_track("und").is_none());
    }

    #[test]
    fn the_source_is_a_complete_text_subtitle_in_the_works_language() {
        let mut audio = stream(1, StreamKind::Audio, "aac", "jpn");
        audio.traits.original = true;
        let mut forced = stream(2, StreamKind::Subtitle, "subrip", "jpn");
        forced.is_forced = true;
        let mut hearing = stream(3, StreamKind::Subtitle, "subrip", "jpn");
        hearing.traits.hearing_impaired = true;
        let english = stream(4, StreamKind::Subtitle, "ass", "eng");
        let pictures = stream(5, StreamKind::Subtitle, "hdmv_pgs_subtitle", "jpn");
        let japanese = stream(6, StreamKind::Subtitle, "subrip", "jpn");
        let all = vec![audio, forced, hearing, english, pictures, japanese];
        assert_eq!(source_track(&all).unwrap().id, StreamId::new(6));
        // Without one in the work's language, English.
        assert_eq!(source_track(&all[..5]).unwrap().id, StreamId::new(4));
        // Pictures, forced and hearing-impaired subtitles are never translated.
        assert!(source_track(&[all[1].clone(), all[2].clone(), all[4].clone()]).is_none());
    }

    #[test]
    fn a_sidecar_is_a_source_by_its_format() {
        let mut sidecar = stream(0, StreamKind::Subtitle, "", "eng");
        sidecar.codec = None;
        sidecar.external_path = Some("file:///m/film.en.srt".to_owned());
        sidecar.subtitle = Some(SubtitleAnalysis {
            format: Some("srt".to_owned()),
            ..SubtitleAnalysis::default()
        });
        assert!(source_track(&[sidecar]).is_some());
    }

    #[test]
    fn each_language_but_the_sources_gets_a_track_after_the_files_own() {
        let english = stream(4, StreamKind::Subtitle, "subrip", "eng");
        let languages = [
            language_of_code("fr").unwrap(),
            language_of_code("en").unwrap(),
        ];
        let tracks = with_translations(vec![english], &languages);
        assert_eq!(tracks.len(), 2);
        let french = &tracks[1];
        assert_eq!(french.language.as_deref(), Some("fra"));
        assert_eq!(
            french.translation.unwrap().source,
            StreamId::new(4),
            "translated from the file's subtitle"
        );
        assert_eq!(
            translated_track(french.id).map(|(file, _)| file),
            Some(PartId::new(7))
        );
        assert!(with_translations(Vec::new(), &languages).is_empty());
    }

    #[test]
    fn reads_and_writes_subrip() {
        let text = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>Hello</i>\r\nthere\r\n\r\n\
                    2\r\n00:01:02.05 --> 00:01:04,000 X1:0\r\nBye\r\n\r\nbroken\r\n";
        let cues = parse_srt(text);
        assert_eq!(
            cues,
            [
                Cue {
                    start_ms: 1500,
                    end_ms: 3000,
                    text: "<i>Hello</i>\nthere".to_owned()
                },
                Cue {
                    start_ms: 62_050,
                    end_ms: 64_000,
                    text: "Bye".to_owned()
                },
            ]
        );
        assert_eq!(
            CueFormat::Srt.document(&cues[1..]),
            "1\n00:01:02,050 --> 00:01:04,000\nBye\n\n"
        );
        let vtt = CueFormat::WebVtt.document(&[Cue {
            start_ms: 0,
            end_ms: 1000,
            text: "{\\an8}Top".to_owned(),
        }]);
        assert_eq!(vtt, "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nTop\n\n");
        assert!(CueFormat::Ass
            .cue(1, &cues[0])
            .ends_with(",{\\i1}Hello{\\i0}\\Nthere\n"));
    }

    #[test]
    fn batches_hold_whole_cues_in_order() {
        let cue = |length: usize| Cue {
            start_ms: 0,
            end_ms: 1,
            text: "x".repeat(length),
        };
        let cues: Vec<Cue> = (0..130).map(|_| cue(10)).collect();
        assert_eq!(batches(&cues), [0..60, 60..120, 120..130]);
        let long = [cue(3_000), cue(3_000), cue(5_000)];
        assert_eq!(batches(&long), [0..1, 1..2, 2..3]);
        assert!(batches(&[]).is_empty());
    }

    async fn set(
        repository: &crate::testing::InMemorySettings,
        cipher: &crate::settings::SettingsCipher,
        values: &[(&str, Option<&str>)],
    ) {
        let updates: Vec<crate::settings::SettingUpdate> = values
            .iter()
            .map(|(key, value)| crate::settings::SettingUpdate {
                key: format!("subtitles.translation.{key}"),
                value: value.map(str::to_owned),
            })
            .collect();
        crate::settings::update_settings(
            repository,
            Some(cipher),
            &updates,
            crate::ids::UserId::new(1),
            0,
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn translation_runs_once_switched_on_with_a_language_a_model_and_a_key() {
        let repository = crate::testing::InMemorySettings::default();
        let cipher = crate::settings::SettingsCipher::from_secret(&"k".repeat(32)).unwrap();
        let config = || config(&repository, Some(&cipher));
        assert_eq!(config().await.unwrap(), None);

        set(
            &repository,
            &cipher,
            &[
                ("enabled", Some("true")),
                ("languages", Some("es,fr")),
                ("model", Some("gpt-4o-mini")),
            ],
        )
        .await;
        assert_eq!(config().await.unwrap(), None, "no key for OpenAI");

        set(&repository, &cipher, &[("api_key", Some("sk-123"))]).await;
        assert_eq!(
            config().await.unwrap(),
            Some(TranslationConfig {
                languages: vec![
                    language_of_code("fr").unwrap(),
                    language_of_code("es").unwrap()
                ],
                provider: "openai".to_owned(),
                model: "gpt-4o-mini".to_owned(),
                api_key: "sk-123".to_owned(),
                endpoint: None,
            })
        );
        // A key that no longer opens is no key.
        let other = crate::settings::SettingsCipher::from_secret(&"o".repeat(32)).unwrap();
        assert_eq!(
            super::config(&repository, Some(&other)).await.unwrap(),
            None
        );

        set(
            &repository,
            &cipher,
            &[
                ("provider", Some("ollama")),
                ("api_key", None),
                ("endpoint", Some("http://localhost:11434")),
            ],
        )
        .await;
        let local = config().await.unwrap().unwrap();
        assert_eq!(local.api_key, "");
        assert_eq!(local.endpoint.as_deref(), Some("http://localhost:11434"));

        for (key, off, on) in [
            ("languages", None, "es"),
            ("model", None, "llama3"),
            ("enabled", Some("false"), "true"),
        ] {
            set(&repository, &cipher, &[(key, off)]).await;
            assert_eq!(config().await.unwrap(), None, "{key}");
            set(&repository, &cipher, &[(key, Some(on))]).await;
            assert!(config().await.unwrap().is_some(), "{key}");
        }
    }
}
