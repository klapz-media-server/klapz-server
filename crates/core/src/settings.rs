//! Server settings: what an owner tunes while the server runs.
//!
//! Every setting is declared here, in [`DEFINITIONS`], with its kind and its default; storage
//! keeps only the values an owner chose. A key is dotted lower-case words, the machinery it
//! drives first (`transcoder.h264.preset`), and a key not declared is refused, never stored.
//! What the process needs before it can read its database — where to listen, the database
//! itself, secrets, directories — stays in the environment.
//!
//! A [`SettingKind::Secret`] is the exception to "storage keeps the value": it is encrypted
//! before it reaches storage, with a key from the environment ([`SettingsCipher`]), and nothing
//! reads it back but the machinery that uses it ([`secret_of`]).

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::password_hash::rand_core::{OsRng, RngCore};
use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::ids::UserId;
use crate::translation;

/// The longest key: a namespace and a few words.
pub const MAX_KEY_LENGTH: usize = 96;

/// The longest value an owner may send, whatever the kind: a value is a word or a number.
pub const MAX_VALUE_LENGTH: usize = 256;

/// The most settings one change names: a ceiling on what one request makes the server check.
pub const MAX_UPDATES: usize = 100;

/// What values a setting takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    /// One of these words, written as listed.
    Choice(&'static [&'static str]),
    /// A whole number between these bounds, both included.
    Integer { minimum: i64, maximum: i64 },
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingDefinition {
    pub key: &'static str,
    pub kind: SettingKind,
    /// The value in force while no owner chose one, in its canonical form.
    pub default: &'static str,
    pub description: &'static str,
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
};

pub const PUBLIC_URL: SettingDefinition = SettingDefinition {
    key: "general.public_url",
    kind: SettingKind::Address,
    default: "",
    description: "The address the server is reached at from outside its network, such as a                   domain or a tunnel leading to it: `https://media.example.com`. Empty when the                   server is only reached at the addresses it listens on.",
};

pub const TRANSLATION_API_KEY: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.api_key",
    kind: SettingKind::Secret,
    default: "",
    description: "The key subtitle translation presents to its provider. Encrypted at rest and \
                  never shown again once written; a provider reached without one, such as a \
                  local Ollama, needs none.",
};

pub const TRANSLATION_ENABLED: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.enabled",
    kind: SettingKind::Boolean,
    default: "false",
    description: "Whether files with a text subtitle offer it translated by a language model \
                  into each of the translation languages, as tracks of their own. A translation \
                  is made the first time a player reads it and kept from then on.",
};

pub const TRANSLATION_ENDPOINT: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.endpoint",
    kind: SettingKind::Text { max_length: 256 },
    default: "",
    description: "Where the provider is reached instead of its own address: an `http` or \
                  `https` base its protocol's paths follow, such as a local Ollama \
                  (`http://localhost:11434/`) or a gateway speaking OpenAI's protocol, up to and \
                  including its `/v1/`. Empty for the provider's own.",
};

pub const TRANSLATION_LANGUAGES: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.languages",
    kind: SettingKind::Languages,
    default: "",
    description: "The languages subtitles are translated into, by their ISO 639-1 codes \
                  separated by commas: `fr,es`. A subtitle already in one of them is not \
                  translated into it.",
};

pub const TRANSLATION_MODEL: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.model",
    kind: SettingKind::Text { max_length: 128 },
    default: "",
    description: "The model that translates, as the provider names it. Translation stays off \
                  until one is named.",
};

pub const TRANSLATION_PROVIDER: SettingDefinition = SettingDefinition {
    key: "subtitles.translation.provider",
    kind: SettingKind::Choice(translation::PROVIDERS),
    default: "openai",
    description: "The service subtitles are translated by, whose API is spoken at its own \
                  address or at the translation endpoint.",
};

/// Every setting, by key.
pub const DEFINITIONS: &[SettingDefinition] = &[
    PUBLIC_URL,
    TRANSLATION_API_KEY,
    TRANSLATION_ENABLED,
    TRANSLATION_ENDPOINT,
    TRANSLATION_LANGUAGES,
    TRANSLATION_MODEL,
    TRANSLATION_PROVIDER,
    H264_PRESET,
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

/// Why a value was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingError {
    /// No setting has this key.
    UnknownSetting,
    /// The value is not one this setting takes.
    InvalidValue,
    /// The same key came twice in one change.
    RepeatedSetting,
    /// A secret was given, and the server has no key to encrypt it with.
    NoSettingsKey,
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
            SettingKind::Integer { minimum, maximum } => value
                .parse::<i64>()
                .ok()
                .filter(|number| (minimum..=maximum).contains(number))
                .map(|number| number.to_string()),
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
            .map(|language| language.code)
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

/// A setting with the value an owner chose for it, if one did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub definition: &'static SettingDefinition,
    pub stored: Option<StoredSetting>,
}

impl Setting {
    /// The value in force. A stored value the setting no longer takes, such as a choice a later
    /// version dropped, gives way to the default rather than reaching the machinery. Always
    /// empty for a secret, which only [`secret`](Self::secret) opens.
    #[must_use]
    pub fn value(&self) -> String {
        if self.definition.kind == SettingKind::Secret {
            return String::new();
        }
        self.stored
            .as_ref()
            .and_then(|stored| self.definition.check(&stored.value).ok())
            .unwrap_or_else(|| self.definition.default.to_owned())
    }

    /// Whether the default is in force: no value chosen, or a secret that does not open, such
    /// as one sealed under an earlier `KLAPZ_SETTINGS_KEY`.
    #[must_use]
    pub fn is_default(&self, cipher: Option<&SettingsCipher>) -> bool {
        self.stored.as_ref().is_none_or(|stored| {
            self.definition.kind == SettingKind::Secret
                && self.opened(cipher, &stored.value).is_none()
        })
    }

    /// A secret in clear, for the machinery that presents it. `None` when none is set, when
    /// this is not a secret, and when the stored one does not open, which is logged rather than
    /// failing whatever needed it.
    #[must_use]
    pub fn secret(&self, cipher: Option<&SettingsCipher>) -> Option<String> {
        if self.definition.kind != SettingKind::Secret {
            return None;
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
    /// The stored values of these keys. A key no owner set is absent.
    async fn stored(&self, keys: &[&str]) -> Result<Vec<StoredSetting>, SettingsError>;

    /// Applies every change, or none.
    async fn apply(
        &self,
        changes: &[SettingChange],
        by: UserId,
        at: i64,
    ) -> Result<(), SettingsError>;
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
        .stored(&[definition.key])
        .await?
        .into_iter()
        .next();
    Ok(Setting { definition, stored }.value())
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
        .stored(&[definition.key])
        .await?
        .into_iter()
        .next();
    Ok(Setting { definition, stored }.secret(cipher))
}

async fn with_stored(
    repository: &dyn SettingsRepository,
    definitions: Vec<&'static SettingDefinition>,
) -> Result<Vec<Setting>, SettingsError> {
    if definitions.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<&str> = definitions
        .iter()
        .map(|definition| definition.key)
        .collect();
    let mut stored = repository.stored(&keys).await?;
    Ok(definitions
        .into_iter()
        .map(|definition| Setting {
            definition,
            stored: stored
                .iter()
                .position(|row| row.key == definition.key)
                .map(|at| stored.swap_remove(at)),
        })
        .collect())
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
    let mut changes = Vec::with_capacity(updates.len());
    let mut rejected = Vec::new();
    for (index, update) in updates.iter().enumerate() {
        let checked = definition(&update.key)
            .ok_or(SettingError::UnknownSetting)
            .and_then(|definition| {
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
    if !rejected.is_empty() {
        return Ok(Err(rejected));
    }
    repository.apply(&changes, by, at).await?;
    let named = changes
        .iter()
        .filter_map(|change| match change {
            SettingChange::Set { key, .. } | SettingChange::Reset { key } => definition(key),
        })
        .collect();
    Ok(Ok(with_stored(repository, named).await?))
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
            },
            default: "2",
            ..H264_PRESET
        };
        assert_eq!(integer.check("+08").as_deref(), Ok("8"));
        assert_eq!(integer.check("16").as_deref(), Ok("16"));
        assert_eq!(integer.check("17"), Err(SettingError::InvalidValue));
        assert_eq!(integer.check("0"), Err(SettingError::InvalidValue));
        assert_eq!(integer.check("2.5"), Err(SettingError::InvalidValue));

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
                stored: None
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
            keys(settings(&repository, Some("transcoder")).await.unwrap()),
            [H264_PRESET.key]
        );
        assert!(settings(&repository, Some("transcode"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            keys(settings(&repository, Some("subtitles")).await.unwrap()),
            [
                TRANSLATION_API_KEY.key,
                TRANSLATION_ENABLED.key,
                TRANSLATION_ENDPOINT.key,
                TRANSLATION_LANGUAGES.key,
                TRANSLATION_MODEL.key,
                TRANSLATION_PROVIDER.key,
            ]
        );
        assert_eq!(
            settings(&repository, None).await.unwrap().len(),
            DEFINITIONS.len()
        );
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
}
