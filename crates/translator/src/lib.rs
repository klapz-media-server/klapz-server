//! Subtitles translated by a language model, through [`genai`]'s one chat API over a dozen
//! providers.
//!
//! The provider an owner names decides the protocol spoken, never the model's name: a model
//! called `gpt-4o` behind `openrouter` is that gateway's. Keys come from the settings alone,
//! never from the environment genai would otherwise read.
//!
//! # Endpoints
//!
//! An endpoint replaces the provider's own address and must be the base its protocol's paths
//! follow, as an `http` or `https` address (a missing final `/` is added). Each provider's own
//! address shows the shape:
//!
//! | Provider | Protocol | Own address |
//! | --- | --- | --- |
//! | `openai` | Chat Completions | `https://api.openai.com/v1/` |
//! | `deepseek` | Chat Completions | `https://api.deepseek.com/v1/` |
//! | `fireworks` | Chat Completions | `https://api.fireworks.ai/inference/v1/` |
//! | `groq` | Chat Completions | `https://api.groq.com/openai/v1/` |
//! | `mistral` | Chat Completions | `https://api.mistral.ai/v1/` |
//! | `openrouter` | Chat Completions | `https://openrouter.ai/api/v1/` |
//! | `together` | Chat Completions | `https://api.together.xyz/v1/` |
//! | `xai` | Chat Completions | `https://api.x.ai/v1/` |
//! | `anthropic` | Messages | `https://api.anthropic.com/v1/` |
//! | `gemini` | `generateContent` | `https://generativelanguage.googleapis.com/v1beta/` |
//! | `cohere` | Chat | `https://api.cohere.com/v1/` |
//! | `ollama` | `api/chat` | `http://localhost:11434/`, the server's root, without `/v1/` |
//!
//! So a gateway speaking Chat Completions (`LiteLLM`, `vLLM`, LM Studio…) is reached as
//! `openai` with its address up to and including `/v1/`, and an Ollama on another machine as
//! `ollama` with `http://host:11434/`.

mod protocol;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest};
use genai::resolver::{AuthData, Endpoint, ProviderConfig};
use genai::{Client, ModelIden};
use klapz_core::translation::{
    BatchRequest, SubtitleTranslator, TranslationConfig, TranslationError,
};

/// A model that has not answered a batch in two minutes is not going to.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A batch is asked twice at most: once more after an answer that does not fit, or a refusal
/// that may pass (a rate limit, an overloaded or unreachable provider).
const ATTEMPTS: u32 = 2;

/// [`SubtitleTranslator`] over the providers of
/// [`PROVIDERS`](klapz_core::translation::PROVIDERS).
#[derive(Debug, Default)]
pub struct LanguageModelTranslator {
    /// One connection pool for every provider, built at first use: a TLS setup that fails is
    /// reported as every request's failure rather than the server's.
    http: OnceLock<Result<reqwest::Client, String>>,
}

impl LanguageModelTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    fn http(&self) -> Result<reqwest::Client, TranslationError> {
        self.http
            .get_or_init(http_client)
            .clone()
            .map_err(TranslationError::Provider)
    }

    /// A client bound to `kind`, with `key` and the endpoint in place of genai's environment
    /// variables and default address.
    fn client(
        &self,
        kind: AdapterKind,
        key: &str,
        endpoint: Option<&str>,
    ) -> Result<Client, TranslationError> {
        let provider = ProviderConfig {
            endpoint: endpoint.map(endpoint_url).transpose()?,
            auth: Some(AuthData::from_single(key)),
        };
        Client::builder()
            .with_reqwest(self.http()?)
            .with_adapter_kind(kind)
            .append_provider_config(kind, provider)
            .build()
            .map_err(|error| provider_failure(&error, key).error)
    }
}

/// rustls on `ring` with Mozilla's roots, as the rest of the server reaches the internet.
fn http_client() -> Result<reqwest::Client, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("cannot set TLS up: {error}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    // A preconfigured TLS setup is used as given, so HTTP/2 is offered here.
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|error| format!("cannot build the HTTP client: {error}"))
}

/// The protocol a provider of the settings speaks.
fn adapter_kind(provider: &str) -> Result<AdapterKind, TranslationError> {
    Ok(match provider {
        "anthropic" => AdapterKind::Anthropic,
        "cohere" => AdapterKind::Cohere,
        "deepseek" => AdapterKind::DeepSeek,
        "fireworks" => AdapterKind::Fireworks,
        "gemini" => AdapterKind::Gemini,
        "groq" => AdapterKind::Groq,
        "mistral" => AdapterKind::Mistral,
        "ollama" => AdapterKind::Ollama,
        "openai" => AdapterKind::OpenAI,
        "openrouter" => AdapterKind::OpenRouter,
        "together" => AdapterKind::Together,
        "xai" => AdapterKind::Xai,
        _ => return Err(TranslationError::UnknownProvider(provider.to_owned())),
    })
}

/// genai appends its paths to the base as text (`{base}chat/completions`), so the base ends
/// with `/`.
fn endpoint_url(endpoint: &str) -> Result<Endpoint, TranslationError> {
    let endpoint = endpoint.trim();
    let scheme = endpoint
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if !matches!(scheme.as_deref(), Some("http" | "https")) {
        return Err(TranslationError::Provider(format!(
            "the endpoint {endpoint} is not an http or https address"
        )));
    }
    let mut url = endpoint.to_owned();
    if !url.ends_with('/') {
        url.push('/');
    }
    Ok(Endpoint::from_owned(url))
}

/// A provider's error, and whether asking again may succeed.
struct Failure {
    error: TranslationError,
    transient: bool,
}

/// The most of a provider's message kept: its error bodies can be pages long.
const MESSAGE_CHARACTERS: usize = 500;

fn provider_failure(error: &genai::Error, key: &str) -> Failure {
    let transient = match error.status() {
        Some(status) => {
            let code = status.as_u16();
            code == 408 || code == 429 || status.is_server_error()
        }
        // No status: the request never got an answer (a timeout, a refused connection), or the
        // answer could not be read.
        None => matches!(
            error,
            genai::Error::WebModelCall { .. }
                | genai::Error::WebAdapterCall { .. }
                | genai::Error::NoChatResponse { .. }
                | genai::Error::ChatResponseGeneration { .. }
        ),
    };
    let message = match error {
        // Its display leads with the whole request, the subtitles sent.
        genai::Error::ChatResponseGeneration { cause, .. } => cause.clone(),
        other => other.to_string(),
    };
    let mut message: String = message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MESSAGE_CHARACTERS)
        .collect();
    // Providers echo a wrong key back in their refusal; ours never reaches a log.
    if !key.is_empty() {
        message = message.replace(key, "[key]");
    }
    Failure {
        error: TranslationError::Provider(message),
        transient,
    }
}

#[async_trait::async_trait]
impl SubtitleTranslator for LanguageModelTranslator {
    async fn translate(
        &self,
        config: &TranslationConfig,
        batch: &BatchRequest<'_>,
    ) -> Result<Vec<String>, TranslationError> {
        if batch.lines.is_empty() {
            return Ok(Vec::new());
        }
        let kind = adapter_kind(&config.provider)?;
        let client = self.client(kind, &config.api_key, config.endpoint.as_deref())?;
        let model = ModelIden::new(kind, config.model.as_str());
        let request = ChatRequest::new(vec![
            ChatMessage::system(protocol::system_prompt(batch)),
            ChatMessage::user(protocol::user_message(batch.lines)),
        ]);
        let options = ChatOptions::default()
            .with_temperature(protocol::TEMPERATURE)
            .with_max_tokens(protocol::max_tokens(batch.lines));
        let mut attempt = 1;
        loop {
            let failure = match client
                .exec_chat(model.clone(), request.clone(), Some(&options))
                .await
            {
                Ok(response) => {
                    match protocol::parse_answer(&response.texts().concat(), batch.lines) {
                        Ok(lines) => return Ok(lines),
                        Err(error) => Failure {
                            error,
                            transient: true,
                        },
                    }
                }
                Err(error) => provider_failure(&error, &config.api_key),
            };
            if !failure.transient || attempt == ATTEMPTS {
                return Err(failure.error);
            }
            tracing::warn!(
                provider = %config.provider,
                model = %config.model,
                error = %failure.error,
                "a subtitle batch is asked again"
            );
            attempt += 1;
        }
    }

    async fn models(
        &self,
        provider: &str,
        config: Option<&TranslationConfig>,
    ) -> Result<Vec<String>, TranslationError> {
        let kind = adapter_kind(provider)?;
        let (key, endpoint) = config
            .filter(|config| config.provider == provider)
            .map_or(("", None), |config| {
                (config.api_key.as_str(), config.endpoint.as_deref())
            });
        let client = self.client(kind, key, endpoint)?;
        // `()`: the key and endpoint the client was built with.
        let mut models = client
            .all_model_names(kind, ())
            .await
            .map_err(|error| provider_failure(&error, key).error)?;
        models.sort_unstable();
        models.dedup();
        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use klapz_core::translation::{language_of_code, PROVIDERS};

    #[test]
    fn every_provider_of_the_settings_speaks_a_protocol() {
        for provider in PROVIDERS {
            assert!(adapter_kind(provider).is_ok(), "{provider} is not mapped");
        }
        assert!(matches!(
            adapter_kind("bedrock"),
            Err(TranslationError::UnknownProvider(name)) if name == "bedrock"
        ));
    }

    #[test]
    fn an_endpoint_is_a_base_ending_with_a_slash() {
        assert_eq!(
            endpoint_url(" http://nas:11434 ").unwrap().base_url(),
            "http://nas:11434/"
        );
        assert_eq!(
            endpoint_url("https://gateway.example/v1/")
                .unwrap()
                .base_url(),
            "https://gateway.example/v1/"
        );
        assert!(endpoint_url("file:///etc/passwd").is_err());
        assert!(endpoint_url("gateway.example/v1").is_err());
    }

    #[test]
    fn the_key_shows_nowhere() {
        let translator = LanguageModelTranslator::new();
        let client = translator
            .client(
                AdapterKind::OpenAI,
                "sk-very-secret",
                Some("https://gateway.example/v1"),
            )
            .unwrap();
        assert!(!format!("{client:?}").contains("sk-very-secret"));
        assert!(!format!("{translator:?}").contains("sk-very-secret"));

        let refusal =
            genai::Error::Internal("Incorrect API key provided: sk-very-secret".to_owned());
        let failure = provider_failure(&refusal, "sk-very-secret");
        assert!(!failure.error.to_string().contains("sk-very-secret"));
        assert!(!failure.transient);
    }

    #[tokio::test]
    async fn an_empty_batch_asks_nothing() {
        let config = TranslationConfig {
            languages: Vec::new(),
            provider: "openai".to_owned(),
            model: "gpt-4o-mini".to_owned(),
            api_key: String::new(),
            // Nothing listens there: a request would fail.
            endpoint: Some("http://127.0.0.1:9/v1/".to_owned()),
        };
        let batch = BatchRequest {
            from: None,
            to: language_of_code("fr").unwrap(),
            lines: &[],
            work: None,
        };
        let translated = LanguageModelTranslator::new()
            .translate(&config, &batch)
            .await
            .unwrap();
        assert!(translated.is_empty());
    }

    /// `KLAPZ_TEST_TRANSLATION_PROVIDER`, `_MODEL` and `_KEY` (and `_ENDPOINT`, optional) name
    /// a provider to translate two lines with.
    #[tokio::test]
    #[ignore = "reaches a provider over the network, with a key of its own"]
    async fn translates_through_a_live_provider() {
        let variable = |name: &str| std::env::var(format!("KLAPZ_TEST_TRANSLATION_{name}")).ok();
        let config = TranslationConfig {
            languages: Vec::new(),
            provider: variable("PROVIDER").unwrap(),
            model: variable("MODEL").unwrap(),
            api_key: variable("KEY").unwrap_or_default(),
            endpoint: variable("ENDPOINT"),
        };
        let lines = vec![
            "<i>Where were you last night?</i>".to_owned(),
            "I was at home.\nAlone.".to_owned(),
        ];
        let batch = BatchRequest {
            from: language_of_code("en"),
            to: language_of_code("fr").unwrap(),
            lines: &lines,
            work: Some("Heat (1995)"),
        };
        let translator = LanguageModelTranslator::new();
        let translated = translator.translate(&config, &batch).await.unwrap();
        assert_eq!(translated.len(), 2);
        assert!(translated[0].starts_with("<i>") && translated[0].ends_with("</i>"));
        let models = translator
            .models(&config.provider, Some(&config))
            .await
            .unwrap();
        assert!(!models.is_empty());
    }
}
