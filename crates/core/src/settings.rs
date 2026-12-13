//! Server settings: what an owner tunes while the server runs.
//!
//! Every setting is declared here, in [`DEFINITIONS`], with its kind and its default; storage
//! keeps only the values an owner chose. A key is dotted lower-case words, the machinery it
//! drives first (`transcoder.h264.preset`), and a key not declared is refused, never stored.
//! What the process needs before it can read its database — where to listen, the database
//! itself, secrets, directories — stays in the environment.
//!
//! A setting declared `per_library` may also be given a value for one library, which that
//! library follows instead of the server's; a library that holds none follows the server.

//!
//! The server's value of a setting can also be set from the environment, in the variable its
//! key names in upper case with its dots as `_` ([`environment_variable`]): read once at start
//! ([`Configured`]), it is in force over the one stored, and no owner can change it. A library
//! holding a value of its own still follows its own.
//!
//! A [`SettingKind::Secret`] is the exception to "storage keeps the value": it is encrypted
//! before it reaches storage, with a key from the environment ([`SettingsCipher`]), and nothing
//! reads it back but the machinery that uses it ([`secret_of`]).

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::password_hash::rand_core::{OsRng, RngCore};
use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::ids::{SectionId, UserId};
use crate::translation;

/// The longest key: a namespace and a few words.
pub const MAX_KEY_LENGTH: usize = 96;

/// The longest value an owner may send, whatever the kind: a value is a word or a number.
pub const MAX_VALUE_LENGTH: usize = 256;

/// The most settings one change names: a ceiling on what one request makes the server check.
pub const MAX_UPDATES: usize = 100;

/// What values a setting takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingKind {
    /// One of these words, written as listed.
    Choice(&'static [&'static str]),
    /// A whole number between these bounds, both included; when `optional`, also empty for
    /// none.
    Integer {
        minimum: i64,
        maximum: i64,
        optional: bool,
    },
    /// A number between these bounds, both included, written in decimal without exponent.
    /// `optional`: empty is a value too, for none.
    Decimal {
        minimum: f64,
        maximum: f64,
        optional: bool,
    },
    /// `true` or `false`.
    Boolean,
    /// An address clients can be sent to, as a pairing takes one: `http` or `https`, a host,
    /// perhaps a port, nothing after. Empty for none.
    Address,
    /// Languages translation knows, by their ISO 639-1 codes separated by commas. Empty for
    /// none.
    Languages,
    /// Free text on one line, this many characters at most. Empty for none.
    Text { max_length: usize },
    /// Text on one line that is written and never read back: encrypted at rest, published as
    /// empty, handed only to the machinery that needs it. Empty for none.
    Secret,
}

/// A setting the server knows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingDefinition {
    pub key: &'static str,
    pub kind: SettingKind,
    /// The value in force while no owner chose one, in its canonical form.
    pub default: &'static str,
    pub description: &'static str,
    /// Whether a library may hold a value of its own, which it follows instead of the server's.
    pub per_library: bool,
    /// Tuning most owners never need, which a client keeps out of sight until asked: its
    /// default is the recommended value.
    pub advanced: bool,
}

impl SettingKind {
    /// Whether the empty value is one this kind takes, meaning none.
    #[must_use]
    pub const fn allows_empty(self) -> bool {
        match self {
            Self::Address | Self::Languages | Self::Text { .. } | Self::Secret => true,
            Self::Integer { optional, .. } | Self::Decimal { optional, .. } => optional,
            Self::Choice(_) | Self::Boolean => false,
        }
    }
}

/// Where a value is kept: the server's, or one library's in place of the server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingScope {
    Server,
    Library(SectionId),
}

/// x264's presets, fastest first: each trades encoding speed for compression.
pub const H264_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
];

pub const H264_PRESET: SettingDefinition = SettingDefinition {
    key: "transcoder.h264.preset",
    kind: SettingKind::Choice(H264_PRESETS),
    // The reference's, for every conversion it was captured making.
    default: "veryfast",
    description: "How hard x264 works on every video the server converts to H.264. A slower \
                  preset makes a smaller or sharper picture at the same bitrate and costs more \
                  processor time; too slow a one cannot keep up with playback. Applies from the \
                  next stream.",
    per_library: false,
    advanced: false,
};

pub const H264_CRF: SettingDefinition = SettingDefinition {
    key: "transcoder.h264.crf",
    // x264's range for 8-bit video, which is all the server encodes.
    kind: SettingKind::Integer {
        minimum: 0,
        maximum: 51,
        optional: true,
    },
    default: "",
    description: "The constant rate factor x264 aims for on every video the server converts to \
                  H.264, from 0 (lossless) to 51: lower is sharper and costs more bits, within \
                  the bitrate the stream's quality allows either way. Empty, each quality keeps \
                  the factor measured on the reference for it, from 16 to 24. Applies from the \
                  next stream.",
    per_library: false,
    advanced: false,
};

pub const PUBLIC_URL: SettingDefinition = SettingDefinition {
    key: "general.public_url",
    kind: SettingKind::Address,
    default: "",
    description: "The address the server is reached at from outside its network, such as a \
                  domain or a tunnel leading to it: `https://media.example.com`. Empty when the \
                  server is only reached at the addresses it listens on.",
    per_library: false,
    advanced: false,
};

/// The most tasks of one kind the analysis runs at once: each a process reading a whole file,
/// often over a network share.
pub const MAX_CONCURRENT_TASKS: i64 = 16;

const fn concurrency(
    key: &'static str,
    default: &'static str,
    description: &'static str,
) -> SettingDefinition {
    SettingDefinition {
        key,
        kind: SettingKind::Integer {
            minimum: 1,
            maximum: MAX_CONCURRENT_TASKS,
            optional: false,
        },
        default,
        description,
        per_library: false,
        advanced: false,
    }
}

pub const HEADERS_CONCURRENCY: SettingDefinition = concurrency(
    "analysis.concurrency.headers",
    "2",
    "How many files have their headers read at once, over every library: the quick analysis \
     that makes a file playable, with its name, size and hashes. Each read is a process \
     reading the start of a file.",
);

pub const DEEP_ANALYSIS_CONCURRENCY: SettingDefinition = concurrency(
    "analysis.concurrency.deep",
    "1",
    "How many files have their packets measured at once, over every library. Each is a \
     process reading a whole file.",
);

pub const SUBTITLE_EXTRACTION_CONCURRENCY: SettingDefinition = concurrency(
    "analysis.concurrency.subtitles",
    "1",
    "How many files have their subtitle tracks extracted at once, over every library. Each is \
     a process reading a whole file.",
);

pub const PREVIEW_THUMBNAILS_CONCURRENCY: SettingDefinition = concurrency(
    "analysis.concurrency.preview_thumbnails",
    "1",
    "How many files have their seeking thumbnails made at once, over every library. Each is a \
     process decoding a whole video, or its key frames.",
);

pub const DEEP_ANALYSIS: SettingDefinition = SettingDefinition {
    key: "analysis.deep",
    kind: SettingKind::Boolean,
    default: "true",
    description: "Whether every file's packets are read once its headers are, to measure its \
                  tracks' bitrates and its duration rather than trust what the file declares. \
                  It reads the whole file. A file's headers, name, size and hashes are always \
                  read.",
    per_library: true,
    advanced: false,
};

pub const SUBTITLE_EXTRACTION: SettingDefinition = SettingDefinition {
    key: "analysis.subtitles",
    kind: SettingKind::Boolean,
    default: "true",
    description: "Whether the subtitle tracks inside every file are extracted to files of their \
                  own, kept by the file's content hash: a copy of a file already extracted is \
                  not extracted again. It reads the whole file.",
    per_library: true,
    advanced: false,
};

pub const PREVIEW_THUMBNAILS: SettingDefinition = SettingDefinition {
    key: "analysis.preview_thumbnails",
    kind: SettingKind::Boolean,
    // The reference's `GenerateBIFBehavior`, as measured: `asap`.
    default: "true",
    description: "Whether every video gets its seeking thumbnails, a picture every two seconds \
                  packed into a BIF, kept by the file's content hash: a copy of a file already \
                  done is not done again. It decodes the whole video.",
    per_library: true,
    advanced: false,
};

pub const PREVIEW_THUMBNAILS_KEY_FRAMES_ONLY: SettingDefinition = SettingDefinition {
    key: "analysis.preview_thumbnails_key_frames_only",
    kind: SettingKind::Boolean,
    default: "false",
    description: "Whether seeking thumbnails are drawn from key frames only: several times \
                  faster, but a picture is the key frame nearest a time, seconds from it where \
                  key frames are far apart. Applies to thumbnails made from then on.",
    per_library: true,
    advanced: false,
};

pub const TRANSLATION_API_KEY: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.api_key",
    kind: SettingKind::Secret,
    default: "",
    description: "The key subtitle translation presents to its provider. Encrypted at rest and \
                  never shown again once written; a provider reached without one, such as a \
                  local Ollama, needs none.",
    per_library: false,
    advanced: false,
};

pub const TRANSLATION_ENABLED: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.enabled",
    kind: SettingKind::Boolean,
    default: "false",
    description: "Whether files with a text subtitle offer it translated by a language model \
                  into each of the translation languages, as tracks of their own. A translation \
                  is made the first time a player reads it and kept from then on.",
    per_library: false,
    advanced: false,
};

pub const TRANSLATION_ENDPOINT: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.endpoint",
    kind: SettingKind::Text { max_length: 256 },
    default: "",
    description: "Where the provider is reached instead of its own address: an `http` or \
                  `https` base its protocol's paths follow, such as a local Ollama \
                  (`http://localhost:11434/`) or a gateway speaking OpenAI's protocol, up to and \
                  including its `/v1/`. Empty for the provider's own.",
    per_library: false,
    advanced: false,
};

pub const TRANSLATION_LANGUAGES: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.languages",
    kind: SettingKind::Languages,
    default: "",
    description: "The languages subtitles are translated into, by their ISO 639-1 codes \
                  separated by commas: `fr,es`. A subtitle already in one of them is not \
                  translated into it.",
    per_library: false,
    advanced: false,
};

pub const TRANSLATION_MODEL: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.model",
    kind: SettingKind::Text { max_length: 128 },
    default: "",
    description: "The model that translates, as the provider names it. Translation stays off \
                  until one is named.",
    per_library: false,
    advanced: false,
};

pub const TRANSLATION_PROVIDER: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.provider",
    kind: SettingKind::Choice(translation::PROVIDERS),
    default: "openai",
    description: "The service subtitles are translated by, whose API is spoken at its own \
                  address or at the translation endpoint.",
    per_library: false,
    advanced: false,
};

pub const DETECT_INTROS: SettingDefinition = SettingDefinition {
    key: "markers.intros.enabled",
    kind: SettingKind::Boolean,
    default: "true",
    description: "Whether the server finds where the intros of series' episodes start and end,                   from their chapters' titles or by comparing the sound of each season's                   episodes, so that players can offer to skip them. An intro set by hand or                   imported is never replaced; turned off, nothing already found is removed.",
    per_library: true,
    advanced: false,
};

pub const DETECT_CREDITS: SettingDefinition = SettingDefinition {
    key: "markers.credits.enabled",
    kind: SettingKind::Boolean,
    default: "true",
    description: "Whether the server finds the credits of films and episodes, from their                   chapters' titles, from how their last quarter looks and, for episodes, from                   the sound a season's endings share, so that players can offer to skip them.                   Credits set by hand or imported are never replaced; turned off, nothing                   already found is removed.",
    per_library: true,
    advanced: false,
};

pub const DETECTION_CONCURRENCY: SettingDefinition = SettingDefinition {
    key: "markers.detection.concurrency",
    kind: SettingKind::Integer {
        minimum: 1,
        maximum: 8,
        optional: false,
    },
    default: "1",
    description: "How many films or seasons the intro and credits detection reads at once, each                   through one ffmpeg process at a time, which decodes a file's sound or its key                   frames, often over a network share. Applies from the next one started.",
    per_library: false,
    advanced: false,
};

pub const MATCHING_CONCURRENCY: SettingDefinition = SettingDefinition {
    key: "matching.concurrency",
    kind: SettingKind::Integer {
        minimum: 1,
        maximum: 16,
        optional: false,
    },
    default: "4",
    description: "How many films or series are matched against their provider at once, over every \
                  library, once a scan has listed them: each searches the provider, fetches its \
                  record and downloads its images. More finishes a new library sooner, and runs \
                  into the provider's rate limits sooner. Applies from the next one started.",
    per_library: false,
    advanced: false,
};

pub const TONE_MAPPING_ENABLED: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.enabled",
    kind: SettingKind::Boolean,
    default: "true",
    description:
        "Every encode of PQ or HLG video is tone-mapped to SDR (BT.709). Off, HDR goes as it \
                  is, washed out on an SDR screen. A player that displays HDR can still get a \
                  copy as it is. Applies from the next stream.",
    per_library: false,
    advanced: false,
};

/// The curves HDR's brightness is drawn onto SDR's with.
pub const TONE_MAPPING_ALGORITHMS: &[&str] = &["bt2390", "hable", "mobius", "reinhard", "clip"];

pub const TONE_MAPPING_ALGORITHM: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.algorithm",
    kind: SettingKind::Choice(TONE_MAPPING_ALGORITHMS),
    // The bundled ffmpeg's software `bt2390` clips at 100 cd/m², and its OpenCL tone mapper has
    // none: hable is what Plex passes too.
    default: "hable",
    description: "The curve HDR brightness is drawn onto SDR with: `hable` (filmic, keeps \
                  highlights, recommended), `mobius` (keeps contrast, may clip highlights), \
                  `reinhard` (simple and bright), `clip` (cuts off whatever is brighter than \
                  SDR) or `bt2390` (ITU-R BT.2390; the bundled ffmpeg's software version clips \
                  everything above 100 cd/m², which is why it is not the default here).",
    per_library: false,
    advanced: true,
};

/// The color range of tone-mapped video: the source's, limited or full.
pub const TONE_MAPPING_RANGES: &[&str] = &["auto", "tv", "pc"];

pub const TONE_MAPPING_RANGE: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.range",
    kind: SettingKind::Choice(TONE_MAPPING_RANGES),
    default: "auto",
    description: "The color range of tone-mapped video: `auto` keeps the source's (recommended), \
                  `tv` is limited range, `pc` full range.",
    per_library: false,
    advanced: true,
};

pub const TONE_MAPPING_DESATURATION: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.desaturation",
    kind: SettingKind::Decimal {
        minimum: 0.0,
        maximum: 10.0,
        optional: false,
    },
    default: "0",
    description: "How strongly colors brighter than SDR shows are desaturated toward white, \
                  which avoids garish highlights at the cost of their color. 0 turns it off \
                  (recommended); ffmpeg's own default is 2.",
    per_library: false,
    advanced: true,
};

pub const TONE_MAPPING_PEAK: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.peak",
    kind: SettingKind::Decimal {
        minimum: 0.0,
        maximum: 100.0,
        optional: false,
    },
    default: "0",
    description: "The brightest the source gets, in multiples of SDR's reference white of \
                  100 cd/m² (ffmpeg's unit, not nits): 10 for a film mastered at 1,000 nits, 100 \
                  for PQ's whole range. 0 reads it from the file's metadata, PQ's whole range \
                  when it has none (recommended). Set it only when a file's metadata is wrong; \
                  `bt2390` ignores it.",
    per_library: false,
    advanced: true,
};

pub const TONE_MAPPING_PARAMETER: SettingDefinition = SettingDefinition {
    key: "transcoder.tone_mapping.parameter",
    kind: SettingKind::Decimal {
        minimum: 0.0,
        maximum: 100.0,
        optional: true,
    },
    default: "",
    description: "Tunes the chosen curve: `mobius`' knee, `reinhard`'s contrast. Empty uses the \
                  curve's own (recommended).",
    per_library: false,
    advanced: true,
};

/// Every setting, by key.
pub const DEFINITIONS: &[SettingDefinition] = &[
    DEEP_ANALYSIS_CONCURRENCY,
    HEADERS_CONCURRENCY,
    PREVIEW_THUMBNAILS_CONCURRENCY,
    SUBTITLE_EXTRACTION_CONCURRENCY,
    DEEP_ANALYSIS,
    PREVIEW_THUMBNAILS,
    PREVIEW_THUMBNAILS_KEY_FRAMES_ONLY,
    SUBTITLE_EXTRACTION,
    PUBLIC_URL,
    DETECT_CREDITS,
    DETECTION_CONCURRENCY,
    DETECT_INTROS,
    MATCHING_CONCURRENCY,
    TRANSLATION_API_KEY,
    TRANSLATION_ENABLED,
    TRANSLATION_ENDPOINT,
    TRANSLATION_LANGUAGES,
    TRANSLATION_MODEL,
    TRANSLATION_PROVIDER,
    H264_CRF,
    H264_PRESET,
    TONE_MAPPING_ALGORITHM,
    TONE_MAPPING_DESATURATION,
    TONE_MAPPING_ENABLED,
    TONE_MAPPING_PARAMETER,
    TONE_MAPPING_PEAK,
    TONE_MAPPING_RANGE,
];

/// The setting declared under this key.
#[must_use]
pub fn definition(key: &str) -> Option<&'static SettingDefinition> {
    DEFINITIONS.iter().find(|definition| definition.key == key)
}

/// Whether `key` is written as a key must be: at least two words separated by dots, each of
/// lower-case ASCII letters, digits and `_`, starting with a letter, `MAX_KEY_LENGTH` at most.
#[must_use]
pub fn is_valid_key(key: &str) -> bool {
    let word = |word: &str| {
        word.starts_with(|c: char| c.is_ascii_lowercase())
            && word
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    key.len() <= MAX_KEY_LENGTH && key.split('.').count() >= 2 && key.split('.').all(word)
}

/// Whether `key` lies in `namespace`: is it, or starts with it and a dot.
#[must_use]
pub fn in_namespace(key: &str, namespace: &str) -> bool {
    key.strip_prefix(namespace)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The environment variable that sets `key` over any value stored: the key in upper case, its
/// dots as `_`, so `transcoder.h264.preset` is `TRANSCODER_H264_PRESET`.
#[must_use]
pub fn environment_variable(key: &str) -> String {
    key.to_ascii_uppercase().replace('.', "_")
}

/// The server's values it was started with, from its environment: each in force over the
/// server's value stored, and read-only to owners. Libraries' own values are not concerned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Configured {
    values: Vec<(&'static str, String)>,
}

/// What a storage that knows of no environment is configured with.
static NOTHING_CONFIGURED: Configured = Configured { values: Vec::new() };

/// An environment variable naming a setting holds a value the setting does not take. The value
/// is not shown: it may be a secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{variable} is not a value `{key}` takes")]
pub struct InvalidConfigured {
    pub variable: String,
    pub key: &'static str,
}

impl Configured {
    /// The value of every setting whose variable `lookup` finds, checked and in canonical form.
    /// A variable set empty is a value: the one for none of an optional setting.
    ///
    /// # Errors
    ///
    /// The first variable whose setting does not take its value.
    pub fn from_environment(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, InvalidConfigured> {
        let mut values = Vec::new();
        for definition in DEFINITIONS {
            let variable = environment_variable(definition.key);
            let Some(value) = lookup(&variable) else {
                continue;
            };
            let value = definition.check(&value).map_err(|_| InvalidConfigured {
                variable,
                key: definition.key,
            })?;
            values.push((definition.key, value));
        }
        Ok(Self { values })
    }

    /// The value `key` was configured with, if it was.
    #[must_use]
    pub fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(configured, _)| *configured == key)
            .map(|(_, value)| value.as_str())
    }

    /// The keys configured, in the order of [`DEFINITIONS`].
    pub fn keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.values.iter().map(|(key, _)| *key)
    }
}

/// Settings storage with the values the server was configured with laid over it.
#[derive(Debug)]
pub struct ConfiguredSettings {
    stored: std::sync::Arc<dyn SettingsRepository>,
    configured: Configured,
}

impl ConfiguredSettings {
    #[must_use]
    pub fn new(stored: std::sync::Arc<dyn SettingsRepository>, configured: Configured) -> Self {
        Self { stored, configured }
    }
}

#[async_trait::async_trait]
impl SettingsRepository for ConfiguredSettings {
    async fn stored(
        &self,
        scope: SettingScope,
        keys: &[&str],
    ) -> Result<Vec<StoredSetting>, SettingsError> {
        self.stored.stored(scope, keys).await
    }

    async fn library_values(
        &self,
        keys: &[&str],
    ) -> Result<Vec<(SectionId, StoredSetting)>, SettingsError> {
        self.stored.library_values(keys).await
    }

    async fn apply(
        &self,
        scope: SettingScope,
        changes: &[SettingChange],
        by: UserId,
        at: i64,
    ) -> Result<(), SettingsError> {
        self.stored.apply(scope, changes, by, at).await
    }

    fn configured(&self) -> &Configured {
        &self.configured
    }
}

/// Why a value was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingError {
    /// No setting has this key.
    UnknownSetting,
    /// The value is not one this setting takes.
    InvalidValue,
    /// The same key came twice in one change.
    RepeatedSetting,
    /// A library was given a value of a setting that is the server's alone.
    ServerOnly,
    /// A secret was given, and the server has no key to encrypt it with.
    NoSettingsKey,
    /// The setting was configured from the environment, which no owner changes.
    ReadOnly,
}

impl SettingDefinition {
    /// The value in its canonical form, if this setting takes it: a choice as listed, a number
    /// without sign or leading zeros, a boolean in lower case, languages once each in the order
    /// translation lists them. Surrounding blanks are ignored. A secret is checked as text, in
    /// clear: it is encrypted after.
    ///
    /// # Errors
    ///
    /// `InvalidValue` when the setting does not take it.
    pub fn check(&self, value: &str) -> Result<String, SettingError> {
        let value = value.trim();
        if value.len() > MAX_VALUE_LENGTH {
            return Err(SettingError::InvalidValue);
        }
        match self.kind {
            SettingKind::Choice(choices) => choices
                .iter()
                .find(|choice| **choice == value)
                .map(|choice| (*choice).to_owned()),
            SettingKind::Integer { optional: true, .. }
            | SettingKind::Decimal { optional: true, .. }
                if value.is_empty() =>
            {
                Some(String::new())
            }
            SettingKind::Integer {
                minimum, maximum, ..
            } => value
                .parse::<i64>()
                .ok()
                .filter(|number| (minimum..=maximum).contains(number))
                .map(|number| number.to_string()),
            SettingKind::Decimal {
                minimum, maximum, ..
            } => plain_decimal(value)
                .and_then(|number| {
                    (number.is_finite() && (minimum..=maximum).contains(&number)).then_some(number)
                })
                // `+ 0.0` turns -0 into 0, and Display writes no exponent.
                .map(|number| (number + 0.0).to_string()),
            SettingKind::Boolean => match value {
                "true" | "false" => Some(value.to_owned()),
                _ => None,
            },
            // Lower case, as a pairing's address is stored; a closing slash is not "after".
            SettingKind::Address => {
                let address = value.strip_suffix('/').unwrap_or(value);
                (address.is_empty() || crate::access::is_connection_uri(address))
                    .then(|| address.to_ascii_lowercase())
            }
            SettingKind::Languages => canonical_languages(value),
            SettingKind::Text { max_length } => (value.chars().count() <= max_length
                && !value.contains(char::is_control))
            .then(|| value.to_owned()),
            SettingKind::Secret => (!value.contains(char::is_control)).then(|| value.to_owned()),
        }
        .ok_or(SettingError::InvalidValue)
    }
}

/// A decimal as the kind takes it: optional leading `-`, digits, at most one `.`, no exponent
/// and no `+`.
fn plain_decimal(value: &str) -> Option<f64> {
    let rest = value.strip_prefix('-').unwrap_or(value);
    let mut seen_dot = false;
    let mut seen_digit = false;
    for c in rest.chars() {
        match c {
            '0'..='9' => seen_digit = true,
            '.' if !seen_dot => seen_dot = true,
            _ => return None,
        }
    }
    seen_digit.then(|| value.parse().ok()).flatten()
}

/// Codes once each and in [`translation::LANGUAGES`] order, so that one choice has one form.
fn canonical_languages(value: &str) -> Option<String> {
    if value.is_empty() {
        return Some(String::new());
    }
    let named = value
        .split(',')
        .map(|code| translation::language_of_code(code.trim()))
        .collect::<Option<Vec<_>>>()?;
    Some(
        translation::LANGUAGES
            .iter()
            .filter(|language| named.contains(language))
            .map(|language| language.code())
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// What secret settings are encrypted with: AES-256-GCM under the SHA-256 of a secret from the
/// environment, each value bound to its key so that a stored value copied under another key
/// does not open.
pub struct SettingsCipher {
    cipher: Aes256Gcm,
}

/// What a stored secret starts with, naming how it was sealed.
const SEALED_PREFIX: &str = "v1:";

const NONCE_BYTES: usize = 12;

impl SettingsCipher {
    /// Below 32 bytes the secret is weaker than the key it is hashed into.
    pub const MIN_SECRET_BYTES: usize = 32;

    /// `None` when the secret is too short.
    #[must_use]
    pub fn from_secret(secret: &str) -> Option<Self> {
        (secret.len() >= Self::MIN_SECRET_BYTES).then(|| Self {
            cipher: Aes256Gcm::new(&Sha256::digest(secret.as_bytes())),
        })
    }

    /// `v1:` and the base64 of a fresh nonce followed by the ciphertext. `None` only when the
    /// cipher refuses the message, which AES-GCM does past 64 GiB.
    fn seal(&self, key: &str, plaintext: &str) -> Option<String> {
        let mut nonce = [0_u8; NONCE_BYTES];
        OsRng.fill_bytes(&mut nonce);
        let ciphertext = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: key.as_bytes(),
                },
            )
            .ok()?;
        let mut sealed = nonce.to_vec();
        sealed.extend(ciphertext);
        Some(format!(
            "{SEALED_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(sealed)
        ))
    }

    /// The plaintext [`seal`](Self::seal) was given for `key`; `None` for anything else, a
    /// value sealed under another secret included.
    fn open(&self, key: &str, stored: &str) -> Option<String> {
        let sealed = base64::engine::general_purpose::STANDARD
            .decode(stored.strip_prefix(SEALED_PREFIX)?)
            .ok()?;
        if sealed.len() < NONCE_BYTES {
            return None;
        }
        let (nonce, ciphertext) = sealed.split_at(NONCE_BYTES);
        let plaintext = self
            .cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: key.as_bytes(),
                },
            )
            .ok()?;
        String::from_utf8(plaintext).ok()
    }
}

impl std::fmt::Debug for SettingsCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsCipher").finish_non_exhaustive()
    }
}

/// A value an owner chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSetting {
    pub key: String,
    pub value: String,
    pub updated_at: i64,
    /// Who chose it. A user deleted since is still named here; the API finds no one.
    pub updated_by: Option<UserId>,
}

/// A setting with the value an owner chose for it, if one did, and the one the server was
/// configured with, if it was.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub definition: &'static SettingDefinition,
    pub stored: Option<StoredSetting>,
    /// From the environment, canonical: in force over `stored`, which it leaves untouched.
    pub configured: Option<String>,
}

impl Setting {
    /// The value in force: the one configured, else the one stored. A stored value the setting
    /// no longer takes, such as a choice a later version dropped, gives way to the default
    /// rather than reaching the machinery. Always empty for a secret, which only
    /// [`secret`](Self::secret) opens.
    #[must_use]
    pub fn value(&self) -> String {
        if self.definition.kind == SettingKind::Secret {
            return String::new();
        }
        if let Some(configured) = &self.configured {
            return configured.clone();
        }
        self.stored
            .as_ref()
            .and_then(|stored| self.definition.check(&stored.value).ok())
            .unwrap_or_else(|| self.definition.default.to_owned())
    }

    /// Whether no owner can change it, its value configured from the environment.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.configured.is_some()
    }

    /// Whether the default is in force: nothing configured and no value chosen, or a secret
    /// that does not open, such as one sealed under an earlier `KLAPZ_SETTINGS_KEY`.
    #[must_use]
    pub fn is_default(&self, cipher: Option<&SettingsCipher>) -> bool {
        if self.is_read_only() {
            return false;
        }
        self.stored.as_ref().is_none_or(|stored| {
            self.definition.kind == SettingKind::Secret
                && self.opened(cipher, &stored.value).is_none()
        })
    }

    /// A secret in clear, for the machinery that presents it: the one configured, in clear
    /// already, else the stored one opened. `None` when none is set, when this is not a secret,
    /// and when the stored one does not open, which is logged rather than failing whatever
    /// needed it.
    #[must_use]
    pub fn secret(&self, cipher: Option<&SettingsCipher>) -> Option<String> {
        if self.definition.kind != SettingKind::Secret {
            return None;
        }
        if let Some(configured) = &self.configured {
            return Some(configured.clone()).filter(|secret| !secret.is_empty());
        }
        let stored = self.stored.as_ref()?;
        let opened = self.opened(cipher, &stored.value);
        if opened.is_none() {
            tracing::warn!(
                key = self.definition.key,
                "a secret setting does not open with KLAPZ_SETTINGS_KEY, and reads as unset"
            );
        }
        opened
    }

    fn opened(&self, cipher: Option<&SettingsCipher>, stored: &str) -> Option<String> {
        cipher?
            .open(self.definition.key, stored)
            .and_then(|plaintext| self.definition.check(&plaintext).ok())
            .filter(|plaintext| !plaintext.is_empty())
    }
}

/// One change to the stored settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingChange {
    /// Keep this value, already checked.
    Set { key: &'static str, value: String },
    /// Forget the value, back to the default.
    Reset { key: &'static str },
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("settings storage failed")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[async_trait::async_trait]
pub trait SettingsRepository: Send + Sync + std::fmt::Debug {
    /// The values of these keys stored in `scope`. A key no owner set there is absent.
    async fn stored(
        &self,
        scope: SettingScope,
        keys: &[&str],
    ) -> Result<Vec<StoredSetting>, SettingsError>;

    /// The values of these keys that libraries hold, by library.
    async fn library_values(
        &self,
        keys: &[&str],
    ) -> Result<Vec<(SectionId, StoredSetting)>, SettingsError>;

    /// Applies every change in `scope`, or none.
    async fn apply(
        &self,
        scope: SettingScope,
        changes: &[SettingChange],
        by: UserId,
        at: i64,
    ) -> Result<(), SettingsError>;

    /// The values the server was configured with, laid over what is stored.
    fn configured(&self) -> &Configured {
        &NOTHING_CONFIGURED
    }
}

/// The settings under `namespace`, or all of them, by key.
///
/// # Errors
///
/// When storage fails.
pub async fn settings(
    repository: &dyn SettingsRepository,
    namespace: Option<&str>,
) -> Result<Vec<Setting>, SettingsError> {
    let definitions: Vec<&'static SettingDefinition> = DEFINITIONS
        .iter()
        .filter(|definition| {
            namespace.is_none_or(|namespace| in_namespace(definition.key, namespace))
        })
        .collect();
    with_stored(repository, definitions).await
}

/// The value in force for one setting.
///
/// # Errors
///
/// When storage fails.
pub async fn value_of(
    repository: &dyn SettingsRepository,
    definition: &'static SettingDefinition,
) -> Result<String, SettingsError> {
    let stored = repository
        .stored(SettingScope::Server, &[definition.key])
        .await?
        .into_iter()
        .next();
    Ok(setting(repository, definition, stored).value())
}

/// The values in force for these settings, the server's, in the order given.
///
/// # Errors
///
/// When storage fails.
pub async fn values_of(
    repository: &dyn SettingsRepository,
    definitions: &[&'static SettingDefinition],
) -> Result<Vec<String>, SettingsError> {
    Ok(with_stored(repository, definitions.to_vec())
        .await?
        .iter()
        .map(Setting::value)
        .collect())
}

/// Where a per-library boolean setting is on: the server's value, and the libraries that hold
/// the other one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub server: bool,
    pub except: Vec<SectionId>,
}

impl Switch {
    #[must_use]
    pub fn is_on(&self, section: SectionId) -> bool {
        self.server != self.except.contains(&section)
    }
}

/// Where each of these per-library boolean settings is on, for every library at once, in the
/// order given: what work run over every library reads before each round of it.
///
/// # Errors
///
/// When storage fails.
pub async fn switches(
    repository: &dyn SettingsRepository,
    definitions: &[&'static SettingDefinition],
) -> Result<Vec<Switch>, SettingsError> {
    let servers = with_stored(repository, definitions.to_vec()).await?;
    let libraries = repository.library_values(&keys(definitions)).await?;
    Ok(servers
        .iter()
        .map(|setting| {
            let definition = setting.definition;
            let server = setting.value() == "true";
            let except = libraries
                .iter()
                .filter(|(_, stored)| stored.key == definition.key)
                .filter(|(_, stored)| {
                    definition
                        .check(&stored.value)
                        .is_ok_and(|value| (value == "true") != server)
                })
                .map(|(section, _)| *section)
                .collect();
            Switch { server, except }
        })
        .collect())
}

/// A per-library setting as one library sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct LibrarySetting {
    /// The server's, which the library follows while it holds no value of its own.
    pub server: Setting,
    /// The library's own value, if an owner chose one.
    pub stored: Option<StoredSetting>,
}

impl LibrarySetting {
    /// The value in force for the library: its own, else the server's. A value of its own the
    /// setting no longer takes gives way to the server's.
    #[must_use]
    pub fn value(&self) -> String {
        self.stored
            .as_ref()
            .and_then(|stored| self.server.definition.check(&stored.value).ok())
            .unwrap_or_else(|| self.server.value())
    }
}

/// The per-library settings under `namespace`, or all of them, as `section` sees them, by key.
///
/// # Errors
///
/// When storage fails.
pub async fn library_settings(
    repository: &dyn SettingsRepository,
    section: SectionId,
    namespace: Option<&str>,
) -> Result<Vec<LibrarySetting>, SettingsError> {
    let definitions: Vec<&'static SettingDefinition> = DEFINITIONS
        .iter()
        .filter(|definition| definition.per_library)
        .filter(|definition| {
            namespace.is_none_or(|namespace| in_namespace(definition.key, namespace))
        })
        .collect();
    of_library(repository, section, definitions).await
}

async fn of_library(
    repository: &dyn SettingsRepository,
    section: SectionId,
    definitions: Vec<&'static SettingDefinition>,
) -> Result<Vec<LibrarySetting>, SettingsError> {
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    let mut stored = repository
        .stored(SettingScope::Library(section), &keys(&definitions))
        .await?;
    Ok(with_stored(repository, definitions)
        .await?
        .into_iter()
        .map(|server| LibrarySetting {
            stored: take(&mut stored, server.definition.key),
            server,
        })
        .collect())
}

fn keys(definitions: &[&'static SettingDefinition]) -> Vec<&'static str> {
    definitions
        .iter()
        .map(|definition| definition.key)
        .collect()
}

fn take(stored: &mut Vec<StoredSetting>, key: &str) -> Option<StoredSetting> {
    stored
        .iter()
        .position(|row| row.key == key)
        .map(|at| stored.swap_remove(at))
}

/// A secret setting in clear, for the machinery that presents it; see [`Setting::secret`].
///
/// # Errors
///
/// When storage fails.
pub async fn secret_of(
    repository: &dyn SettingsRepository,
    cipher: Option<&SettingsCipher>,
    definition: &'static SettingDefinition,
) -> Result<Option<String>, SettingsError> {
    let stored = repository
        .stored(SettingScope::Server, &[definition.key])
        .await?
        .into_iter()
        .next();
    Ok(setting(repository, definition, stored).secret(cipher))
}

async fn with_stored(
    repository: &dyn SettingsRepository,
    definitions: Vec<&'static SettingDefinition>,
) -> Result<Vec<Setting>, SettingsError> {
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    let mut stored = repository
        .stored(SettingScope::Server, &keys(&definitions))
        .await?;
    Ok(definitions
        .into_iter()
        .map(|definition| {
            let stored = take(&mut stored, definition.key);
            setting(repository, definition, stored)
        })
        .collect())
}

fn setting(
    repository: &dyn SettingsRepository,
    definition: &'static SettingDefinition,
    stored: Option<StoredSetting>,
) -> Setting {
    Setting {
        definition,
        stored,
        configured: repository
            .configured()
            .value(definition.key)
            .map(str::to_owned),
    }
}

/// What an owner asked of one setting: a value, or `None` for the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingUpdate {
    pub key: String,
    pub value: Option<String>,
}

/// One asked change refused, by its place in the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejected {
    pub index: usize,
    pub error: SettingError,
}

/// Checks every update, then applies them all at once; one refused, none is applied. The
/// settings named, as they now are, in the order asked. A secret is encrypted with `cipher`
/// before storage sees it, and refused without one; an empty secret is forgotten, as `None`
/// forgets any value.
///
/// # Errors
///
/// When storage fails.
pub async fn update_settings(
    repository: &dyn SettingsRepository,
    cipher: Option<&SettingsCipher>,
    updates: &[SettingUpdate],
    by: UserId,
    at: i64,
) -> Result<Result<Vec<Setting>, Vec<Rejected>>, SettingsError> {
    let changes = match checked(
        updates,
        SettingScope::Server,
        repository.configured(),
        cipher,
    ) {
        Ok(changes) => changes,
        Err(rejected) => return Ok(Err(rejected)),
    };
    repository
        .apply(SettingScope::Server, &changes, by, at)
        .await?;
    Ok(Ok(with_stored(repository, named(&changes)).await?))
}

/// Checks every update of a library's own values, then applies them all at once, as
/// [`update_settings`] does: a value is the library's own, `None` makes it follow the server
/// again. Only a per-library setting is taken.
///
/// # Errors
///
/// When storage fails.
pub async fn update_library_settings(
    repository: &dyn SettingsRepository,
    section: SectionId,
    updates: &[SettingUpdate],
    by: UserId,
    at: i64,
) -> Result<Result<Vec<LibrarySetting>, Vec<Rejected>>, SettingsError> {
    let scope = SettingScope::Library(section);
    // No secret is a library's: `checked` refuses one before it would need a key.
    let changes = match checked(updates, scope, repository.configured(), None) {
        Ok(changes) => changes,
        Err(rejected) => return Ok(Err(rejected)),
    };
    repository.apply(scope, &changes, by, at).await?;
    Ok(Ok(of_library(repository, section, named(&changes)).await?))
}

fn checked(
    updates: &[SettingUpdate],
    scope: SettingScope,
    configured: &Configured,
    cipher: Option<&SettingsCipher>,
) -> Result<Vec<SettingChange>, Vec<Rejected>> {
    let mut changes = Vec::with_capacity(updates.len());
    let mut rejected = Vec::new();
    for (index, update) in updates.iter().enumerate() {
        let checked = definition(&update.key)
            .ok_or(SettingError::UnknownSetting)
            .and_then(|definition| {
                if matches!(scope, SettingScope::Library(_)) && !definition.per_library {
                    return Err(SettingError::ServerOnly);
                }
                if scope == SettingScope::Server && configured.value(definition.key).is_some() {
                    return Err(SettingError::ReadOnly);
                }
                if updates[..index]
                    .iter()
                    .any(|before| before.key == update.key)
                {
                    return Err(SettingError::RepeatedSetting);
                }
                let key = definition.key;
                let Some(value) = &update.value else {
                    return Ok(SettingChange::Reset { key });
                };
                let value = definition.check(value)?;
                if definition.kind != SettingKind::Secret {
                    return Ok(SettingChange::Set { key, value });
                }
                if value.is_empty() {
                    return Ok(SettingChange::Reset { key });
                }
                let cipher = cipher.ok_or(SettingError::NoSettingsKey)?;
                // Sealing fails only past 64 GiB, which `check` keeps far out of reach.
                let value = cipher.seal(key, &value).ok_or(SettingError::InvalidValue)?;
                Ok(SettingChange::Set { key, value })
            });
        match checked {
            Ok(change) => changes.push(change),
            Err(error) => rejected.push(Rejected { index, error }),
        }
    }
    if rejected.is_empty() {
        Ok(changes)
    } else {
        Err(rejected)
    }
}

fn named(changes: &[SettingChange]) -> Vec<&'static SettingDefinition> {
    changes
        .iter()
        .filter_map(|change| match change {
            SettingChange::Set { key, .. } | SettingChange::Reset { key } => definition(key),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    // A panicking test is a failing test, which is the intended reporting mechanism.
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::testing::InMemorySettings;

    #[test]
    fn every_definition_is_well_formed() {
        for (index, definition) in DEFINITIONS.iter().enumerate() {
            assert!(is_valid_key(definition.key), "{}", definition.key);
            assert_eq!(
                definition.check(definition.default).as_deref(),
                Ok(definition.default),
                "{} defaults to a value it refuses",
                definition.key
            );
            assert!(!definition.description.is_empty(), "{}", definition.key);
            // A secret's default would be published, which a secret never is.
            if definition.kind == SettingKind::Secret {
                assert_eq!(definition.default, "", "{}", definition.key);
            }
            if let Some(next) = DEFINITIONS.get(index + 1) {
                assert!(definition.key < next.key, "{} out of order", next.key);
            }
        }
    }

    #[test]
    fn keys_are_dotted_lower_case_words() {
        for key in ["transcoder.h264.preset", "scanner.deep_analysis", "a.b2"] {
            assert!(is_valid_key(key), "{key}");
        }
        for key in [
            "transcoder",
            "Transcoder.preset",
            "transcoder..preset",
            ".transcoder",
            "transcoder.",
            "transcoder.2pass",
            "transcoder.h264-preset",
            "transcoder.h264 preset",
            "",
        ] {
            assert!(!is_valid_key(key), "{key}");
        }
        assert!(!is_valid_key(&format!("a.{}", "b".repeat(MAX_KEY_LENGTH))));
    }

    #[test]
    fn a_namespace_holds_whole_words() {
        assert!(in_namespace("transcoder.h264.preset", "transcoder"));
        assert!(in_namespace("transcoder.h264.preset", "transcoder.h264"));
        assert!(in_namespace(
            "transcoder.h264.preset",
            "transcoder.h264.preset"
        ));
        assert!(!in_namespace("transcoder.h264.preset", "transcoder.h26"));
        assert!(!in_namespace("transcoders.x", "transcoder"));
    }

    #[test]
    fn values_are_checked_by_kind_and_written_canonically() {
        let choice = H264_PRESET;
        assert_eq!(choice.check(" slow ").as_deref(), Ok("slow"));
        assert_eq!(choice.check("Slow"), Err(SettingError::InvalidValue));
        assert_eq!(choice.check("placebo"), Err(SettingError::InvalidValue));

        let integer = SettingDefinition {
            kind: SettingKind::Integer {
                minimum: 1,
                maximum: 16,
                optional: false,
            },
            default: "2",
            ..H264_PRESET
        };
        assert_eq!(integer.check("+08").as_deref(), Ok("8"));
        assert_eq!(integer.check("16").as_deref(), Ok("16"));
        assert_eq!(integer.check("17"), Err(SettingError::InvalidValue));
        assert_eq!(integer.check("0"), Err(SettingError::InvalidValue));
        assert_eq!(integer.check("2.5"), Err(SettingError::InvalidValue));
        assert_eq!(integer.check(""), Err(SettingError::InvalidValue));

        let optional = H264_CRF;
        assert_eq!(optional.check(" ").as_deref(), Ok(""));
        assert_eq!(optional.check("0").as_deref(), Ok("0"));
        assert_eq!(optional.check("051").as_deref(), Ok("51"));
        assert_eq!(optional.check("52"), Err(SettingError::InvalidValue));
        assert_eq!(optional.check("-1"), Err(SettingError::InvalidValue));
        assert_eq!(optional.check("auto"), Err(SettingError::InvalidValue));

        let decimal = TONE_MAPPING_DESATURATION;
        assert_eq!(decimal.check(" 0.50 ").as_deref(), Ok("0.5"));
        assert_eq!(decimal.check("-0").as_deref(), Ok("0"));
        assert_eq!(decimal.check("0.0000001").as_deref(), Ok("0.0000001"));
        for refused in [
            "10.5", "-1", "", "NaN", "inf", "1,5", "2;rm", "1e1", "1E1", "+2", "2e0",
        ] {
            assert_eq!(
                decimal.check(refused),
                Err(SettingError::InvalidValue),
                "{refused}"
            );
        }
        let optional_decimal = TONE_MAPPING_PARAMETER;
        assert_eq!(optional_decimal.check("  ").as_deref(), Ok(""));
        assert_eq!(optional_decimal.check("0.3").as_deref(), Ok("0.3"));
        assert!(optional_decimal.kind.allows_empty() && !decimal.kind.allows_empty());

        let boolean = SettingDefinition {
            kind: SettingKind::Boolean,
            default: "false",
            ..H264_PRESET
        };
        assert_eq!(boolean.check("true").as_deref(), Ok("true"));
        assert_eq!(boolean.check("1"), Err(SettingError::InvalidValue));
        assert_eq!(boolean.check("TRUE"), Err(SettingError::InvalidValue));

        let address = PUBLIC_URL;
        assert_eq!(
            address.check(" https://Media.Example.com/ ").as_deref(),
            Ok("https://media.example.com")
        );
        assert_eq!(
            address.check("http://192.168.1.2:32500").as_deref(),
            Ok("http://192.168.1.2:32500")
        );
        assert_eq!(address.check("").as_deref(), Ok(""));
        for refused in [
            "media.example.com",
            "ftp://media.example.com",
            "https://media.example.com/web",
            "https://media.example.com?a=1",
            "https://user@media.example.com",
            "https://media.example.com:0",
        ] {
            assert_eq!(
                address.check(refused),
                Err(SettingError::InvalidValue),
                "{refused}"
            );
        }

        assert_eq!(
            choice.check(&"s".repeat(MAX_VALUE_LENGTH + 1)),
            Err(SettingError::InvalidValue)
        );
    }

    #[test]
    fn a_stored_value_no_longer_taken_gives_way_to_the_default() {
        let setting = |value: &str| Setting {
            configured: None,
            definition: &H264_PRESET,
            stored: Some(StoredSetting {
                key: H264_PRESET.key.to_owned(),
                value: value.to_owned(),
                updated_at: 0,
                updated_by: None,
            }),
        };
        assert_eq!(setting("slow").value(), "slow");
        assert_eq!(setting("placebo").value(), "veryfast");
        assert_eq!(
            Setting {
                definition: &H264_PRESET,
                stored: None,
                configured: None,
            }
            .value(),
            "veryfast"
        );
    }

    fn update(key: &str, value: Option<&str>) -> SettingUpdate {
        SettingUpdate {
            key: key.to_owned(),
            value: value.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn an_update_is_applied_whole_or_not_at_all() {
        let repository = InMemorySettings::default();
        let owner = UserId::new(1);

        let refused = update_settings(
            &repository,
            None,
            &[
                update(H264_PRESET.key, Some("slow")),
                update("transcoder.h265.preset", Some("slow")),
                update(H264_PRESET.key, Some("fast")),
            ],
            owner,
            100,
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            refused,
            [
                Rejected {
                    index: 1,
                    error: SettingError::UnknownSetting
                },
                Rejected {
                    index: 2,
                    error: SettingError::RepeatedSetting
                },
            ]
        );
        assert_eq!(
            value_of(&repository, &H264_PRESET).await.unwrap(),
            "veryfast"
        );

        let applied = update_settings(
            &repository,
            None,
            &[update(H264_PRESET.key, Some(" slow"))],
            owner,
            200,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].value(), "slow");
        let stored = applied[0].stored.as_ref().unwrap();
        assert_eq!((stored.updated_at, stored.updated_by), (200, Some(owner)));

        let reset = update_settings(
            &repository,
            None,
            &[update(H264_PRESET.key, None)],
            owner,
            300,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reset[0].stored, None);
        assert_eq!(
            value_of(&repository, &H264_PRESET).await.unwrap(),
            "veryfast"
        );
    }

    #[tokio::test]
    async fn a_namespace_lists_its_settings_only() {
        let repository = InMemorySettings::default();
        let keys = |settings: Vec<Setting>| -> Vec<&str> {
            settings
                .iter()
                .map(|setting| setting.definition.key)
                .collect()
        };
        assert_eq!(
            keys(
                settings(&repository, Some("transcoder.h264"))
                    .await
                    .unwrap()
            ),
            [H264_CRF.key, H264_PRESET.key]
        );
        assert_eq!(
            keys(settings(&repository, Some("transcoder")).await.unwrap()).len(),
            8
        );
        assert_eq!(
            keys(
                settings(&repository, Some("transcoder.tone_mapping"))
                    .await
                    .unwrap()
            )
            .len(),
            6
        );
        assert!(settings(&repository, Some("transcode"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            settings(&repository, None).await.unwrap().len(),
            DEFINITIONS.len()
        );
    }

    #[tokio::test]
    async fn a_library_follows_the_server_until_it_holds_a_value_of_its_own() {
        let repository = InMemorySettings::default();
        let owner = UserId::new(1);
        let (films, series) = (SectionId::new(1), SectionId::new(2));
        let deep = |section| {
            let repository = &repository;
            async move {
                library_settings(repository, section, Some(DEEP_ANALYSIS.key))
                    .await
                    .unwrap()
                    .remove(0)
                    .value()
            }
        };
        assert_eq!(deep(films).await, "true");

        update_settings(
            &repository,
            None,
            &[update(DEEP_ANALYSIS.key, Some("false"))],
            owner,
            10,
        )
        .await
        .unwrap()
        .unwrap();
        let changed = update_library_settings(
            &repository,
            series,
            &[update(DEEP_ANALYSIS.key, Some("true"))],
            owner,
            20,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(changed[0].value(), "true");
        assert_eq!(changed[0].server.value(), "false");
        assert_eq!(
            (deep(films).await, deep(series).await),
            ("false".to_owned(), "true".to_owned())
        );
        assert_eq!(
            value_of(&repository, &DEEP_ANALYSIS).await.unwrap(),
            "false",
            "the server's own value is unchanged"
        );

        let deep_analysis = switches(&repository, &[&DEEP_ANALYSIS, &SUBTITLE_EXTRACTION])
            .await
            .unwrap();
        assert!(!deep_analysis[0].is_on(films));
        assert!(deep_analysis[0].is_on(series));
        assert!(deep_analysis[1].is_on(films) && deep_analysis[1].is_on(series));

        update_library_settings(
            &repository,
            series,
            &[update(DEEP_ANALYSIS.key, None)],
            owner,
            30,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(deep(series).await, "false", "it follows the server again");
    }

    #[tokio::test]
    async fn a_library_takes_no_value_of_a_setting_that_is_the_servers_alone() {
        let repository = InMemorySettings::default();
        let refused = update_library_settings(
            &repository,
            SectionId::new(1),
            &[
                update(SUBTITLE_EXTRACTION.key, Some("false")),
                update(H264_PRESET.key, Some("slow")),
            ],
            UserId::new(1),
            10,
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            refused,
            [Rejected {
                index: 1,
                error: SettingError::ServerOnly
            }]
        );
        assert_eq!(
            library_settings(&repository, SectionId::new(1), None)
                .await
                .unwrap()
                .iter()
                .map(|setting| setting.server.definition.key)
                .collect::<Vec<_>>(),
            [
                DEEP_ANALYSIS.key,
                PREVIEW_THUMBNAILS.key,
                PREVIEW_THUMBNAILS_KEY_FRAMES_ONLY.key,
                SUBTITLE_EXTRACTION.key,
                DETECT_CREDITS.key,
                DETECT_INTROS.key
            ],
            "nothing was kept, and only per-library settings are listed"
        );
        assert!(library_settings(&repository, SectionId::new(1), None)
            .await
            .unwrap()
            .iter()
            .all(|setting| setting.stored.is_none()));
    }

    #[test]
    fn languages_are_known_codes_once_each_in_the_tables_order() {
        let languages = TRANSLATION_LANGUAGES;
        assert_eq!(languages.check(" es , fr,es ").as_deref(), Ok("fr,es"));
        assert_eq!(languages.check("en").as_deref(), Ok("en"));
        assert_eq!(languages.check("").as_deref(), Ok(""));
        for refused in ["xx", "fr,xx", "fr,,es", "fra", "FR", "fr;es"] {
            assert_eq!(
                languages.check(refused),
                Err(SettingError::InvalidValue),
                "{refused}"
            );
        }
    }

    #[test]
    fn text_is_one_line_of_bounded_length() {
        let model = TRANSLATION_MODEL;
        assert_eq!(model.check("  gpt-4o-mini ").as_deref(), Ok("gpt-4o-mini"));
        assert_eq!(
            model.check("é".repeat(128).as_str()).as_deref(),
            Ok(&*"é".repeat(128))
        );
        assert_eq!(
            model.check(&"m".repeat(129)),
            Err(SettingError::InvalidValue)
        );
        assert_eq!(model.check("a\nb"), Err(SettingError::InvalidValue));
        assert_eq!(model.check("a\u{7}b"), Err(SettingError::InvalidValue));
        assert_eq!(
            TRANSLATION_API_KEY.check("sk\tx"),
            Err(SettingError::InvalidValue)
        );
    }

    fn cipher(secret: &str) -> SettingsCipher {
        SettingsCipher::from_secret(&secret.repeat(32)).unwrap()
    }

    #[test]
    fn a_settings_key_is_long_enough_and_never_printed() {
        assert!(SettingsCipher::from_secret(&"k".repeat(31)).is_none());
        let cipher = SettingsCipher::from_secret(&"k".repeat(32)).unwrap();
        assert_eq!(format!("{cipher:?}"), "SettingsCipher { .. }");
    }

    #[test]
    fn a_sealed_secret_opens_only_under_its_secret_and_its_key() {
        let cipher = cipher("a");
        let sealed = cipher.seal(TRANSLATION_API_KEY.key, "sk-123").unwrap();
        assert!(sealed.starts_with("v1:"));
        assert!(!sealed.contains("sk-123"));
        assert_ne!(
            sealed,
            cipher.seal(TRANSLATION_API_KEY.key, "sk-123").unwrap(),
            "every seal draws its own nonce"
        );
        assert_eq!(
            cipher.open(TRANSLATION_API_KEY.key, &sealed).as_deref(),
            Some("sk-123")
        );
        assert_eq!(cipher.open(TRANSLATION_MODEL.key, &sealed), None);
        assert_eq!(
            self::cipher("b").open(TRANSLATION_API_KEY.key, &sealed),
            None
        );
        assert_eq!(cipher.open(TRANSLATION_API_KEY.key, "sk-123"), None);
        assert_eq!(cipher.open(TRANSLATION_API_KEY.key, "v1:AAAA"), None);
    }

    #[tokio::test]
    async fn a_secret_is_stored_sealed_and_never_shown() {
        let repository = InMemorySettings::default();
        let owner = UserId::new(1);
        let cipher = cipher("a");
        let written = update_settings(
            &repository,
            Some(&cipher),
            &[update(TRANSLATION_API_KEY.key, Some(" sk-123 "))],
            owner,
            10,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(written[0].value(), "");
        assert!(!written[0].is_default(Some(&cipher)));
        let stored = &written[0].stored.as_ref().unwrap().value;
        assert!(stored.starts_with("v1:") && !stored.contains("sk-123"));
        assert_eq!(
            value_of(&repository, &TRANSLATION_API_KEY).await.unwrap(),
            ""
        );
        assert_eq!(
            secret_of(&repository, Some(&cipher), &TRANSLATION_API_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("sk-123")
        );

        // Under another key, or none, it reads as unset rather than failing.
        let other = self::cipher("b");
        assert_eq!(
            secret_of(&repository, Some(&other), &TRANSLATION_API_KEY)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            secret_of(&repository, None, &TRANSLATION_API_KEY)
                .await
                .unwrap(),
            None
        );
        let listed = settings(&repository, Some(TRANSLATION_API_KEY.key))
            .await
            .unwrap();
        assert!(listed[0].is_default(Some(&other)));
        assert!(listed[0].is_default(None));

        // An empty secret is forgotten, as null is, and needs no key.
        let emptied = update_settings(
            &repository,
            None,
            &[update(TRANSLATION_API_KEY.key, Some(""))],
            owner,
            20,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(emptied[0].stored, None);
    }

    #[tokio::test]
    async fn a_secret_is_refused_without_a_settings_key_but_forgotten_without_one() {
        let repository = InMemorySettings::default();
        let owner = UserId::new(1);
        let refused = update_settings(
            &repository,
            None,
            &[
                update(TRANSLATION_MODEL.key, Some("gpt-4o-mini")),
                update(TRANSLATION_API_KEY.key, Some("sk-123")),
            ],
            owner,
            10,
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            refused,
            [Rejected {
                index: 1,
                error: SettingError::NoSettingsKey
            }]
        );
        assert_eq!(value_of(&repository, &TRANSLATION_MODEL).await.unwrap(), "");

        update_settings(
            &repository,
            Some(&cipher("a")),
            &[update(TRANSLATION_API_KEY.key, Some("sk-123"))],
            owner,
            20,
        )
        .await
        .unwrap()
        .unwrap();
        let reset = update_settings(
            &repository,
            None,
            &[update(TRANSLATION_API_KEY.key, None)],
            owner,
            30,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reset[0].stored, None);
    }

    #[test]
    fn every_setting_has_a_variable_of_its_own() {
        assert_eq!(
            environment_variable(H264_PRESET.key),
            "TRANSCODER_H264_PRESET"
        );
        assert_eq!(
            environment_variable(PREVIEW_THUMBNAILS_KEY_FRAMES_ONLY.key),
            "ANALYSIS_PREVIEW_THUMBNAILS_KEY_FRAMES_ONLY"
        );
        let mut variables: Vec<String> = DEFINITIONS
            .iter()
            .map(|definition| environment_variable(definition.key))
            .collect();
        variables.sort();
        variables.dedup();
        assert_eq!(variables.len(), DEFINITIONS.len());
    }

    fn environment<'a>(
        variables: &'a [(&'a str, &'a str)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn the_environment_is_checked_and_kept_canonical() {
        let configured = Configured::from_environment(environment(&[
            ("TRANSCODER_H264_PRESET", " slow "),
            ("GENERAL_PUBLIC_URL", ""),
            ("transcoder_h264_crf", "20"),
            ("KLAPZ_BIND", "0.0.0.0:32500"),
        ]))
        .unwrap();
        assert_eq!(configured.value(H264_PRESET.key), Some("slow"));
        assert_eq!(configured.value(PUBLIC_URL.key), Some(""));
        assert_eq!(configured.value(H264_CRF.key), None, "names are upper case");
        assert_eq!(
            configured.keys().collect::<Vec<_>>(),
            [PUBLIC_URL.key, H264_PRESET.key]
        );

        let refused = Configured::from_environment(environment(&[(
            "SUBTITLES_TRANSLATION_API_KEY",
            "two\nlines",
        )]))
        .unwrap_err();
        assert_eq!(refused.key, TRANSLATION_API_KEY.key);
        assert!(!refused.to_string().contains("lines"), "{refused}");
    }

    fn configured(
        variables: &[(&str, &str)],
    ) -> (std::sync::Arc<InMemorySettings>, ConfiguredSettings) {
        let stored = std::sync::Arc::new(InMemorySettings::default());
        let configured = ConfiguredSettings::new(
            std::sync::Arc::clone(&stored) as std::sync::Arc<dyn SettingsRepository>,
            Configured::from_environment(environment(variables)).unwrap(),
        );
        (stored, configured)
    }

    #[tokio::test]
    async fn the_environment_wins_over_what_is_stored_and_cannot_be_changed() {
        let (stored, repository) = configured(&[("TRANSCODER_H264_PRESET", "slow")]);
        let owner = UserId::new(1);
        update_settings(
            stored.as_ref(),
            None,
            &[update(H264_PRESET.key, Some("fast"))],
            owner,
            10,
        )
        .await
        .unwrap()
        .unwrap();

        let listed = settings(&repository, Some("transcoder.h264.preset"))
            .await
            .unwrap();
        assert_eq!(listed[0].value(), "slow");
        assert!(listed[0].is_read_only() && !listed[0].is_default(None));
        assert_eq!(
            listed[0]
                .stored
                .as_ref()
                .map(|stored| stored.value.as_str()),
            Some("fast"),
            "what was stored is kept for when the variable goes"
        );

        let refused = update_settings(
            &repository,
            None,
            &[
                update(H264_CRF.key, Some("20")),
                update(H264_PRESET.key, None),
            ],
            owner,
            20,
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            refused,
            [Rejected {
                index: 1,
                error: SettingError::ReadOnly
            }]
        );
        assert_eq!(value_of(&repository, &H264_CRF).await.unwrap(), "");
    }

    #[tokio::test]
    async fn a_library_keeps_its_own_value_over_what_the_environment_sets() {
        let (stored, repository) = configured(&[("ANALYSIS_DEEP", "false")]);
        let owner = UserId::new(1);
        let films = SectionId::new(1);
        update_library_settings(
            stored.as_ref(),
            films,
            &[update(DEEP_ANALYSIS.key, Some("true"))],
            owner,
            10,
        )
        .await
        .unwrap()
        .unwrap();

        let series = SectionId::new(2);
        let seen = library_settings(&repository, films, Some(DEEP_ANALYSIS.key))
            .await
            .unwrap();
        assert_eq!(seen[0].value(), "true");
        assert_eq!(seen[0].server.value(), "false");
        let switch = switches(&repository, &[&DEEP_ANALYSIS]).await.unwrap();
        assert!(switch[0].is_on(films));
        assert!(
            !switch[0].is_on(series),
            "a library of none follows the environment"
        );

        update_library_settings(
            &repository,
            films,
            &[update(DEEP_ANALYSIS.key, None)],
            owner,
            20,
        )
        .await
        .unwrap()
        .unwrap();
        let seen = library_settings(&repository, films, Some(DEEP_ANALYSIS.key))
            .await
            .unwrap();
        assert_eq!(seen[0].value(), "false");
    }

    #[tokio::test]
    async fn a_secret_from_the_environment_needs_no_settings_key() {
        let (_, repository) = configured(&[("SUBTITLES_TRANSLATION_API_KEY", "sk-env")]);
        assert_eq!(
            secret_of(&repository, None, &TRANSLATION_API_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("sk-env")
        );
        assert_eq!(
            value_of(&repository, &TRANSLATION_API_KEY).await.unwrap(),
            ""
        );

        let (_, forgotten) = configured(&[("SUBTITLES_TRANSLATION_API_KEY", "")]);
        assert_eq!(
            secret_of(&forgotten, None, &TRANSLATION_API_KEY)
                .await
                .unwrap(),
            None
        );
    }
}
