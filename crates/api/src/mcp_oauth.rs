//! Signing an MCP client in through OAuth, on the official API: the registration, the user's
//! approval and the token exchange that `/oauth/…` binds onto, and what the approval page shows.
//!
//! The rules are `core::oauth`'s; this only checks the caller and shapes the answers. The
//! token exchange is open to anyone, as the token endpoint is: what it takes, a code with its
//! verifier or a refresh token, is the credential.

use async_graphql::{Context, Enum, InputObject, Object, Result, SimpleObject};
use klapz_core::access::Extension;
use klapz_core::now_epoch;
use klapz_core::oauth::{
    checked_client, is_challenge, redirect_allowed, redirect_host, Approval, Client, CodeExchange,
    OAuthError, RegistrationError, Tokens,
};

use crate::access::require_caller;
use crate::account::sessions;
use crate::schema::ApiContext;

/// The only PKCE method a client may use.
const S256: &str = "S256";

/// Why an MCP client's registration or approval was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum McpAuthorizationErrorCode {
    /// No client has this `clientId`, or it registered no such redirect URI. Nothing may be
    /// sent to that address.
    InvalidClient,
    /// A redirect URI is neither https nor on the loopback, or holds a fragment.
    InvalidRedirectUri,
    /// A client registers 1 to 8 redirect URIs.
    RedirectUriCount,
    /// PKCE is required, with `S256` and a challenge of 43 base64url characters.
    InvalidChallenge,
    /// An owner has not switched the caller's MCP extension on: the client is told the
    /// access was denied.
    ExtensionDisabled,
}

/// A problem with what was asked.
#[derive(Debug, Clone, SimpleObject)]
pub struct McpAuthorizationError {
    /// The input field at fault, as a path from the input's root. Empty when the fault is
    /// not one field's.
    pub field: Vec<String>,
    /// What went wrong, for a person.
    pub message: String,
    /// What went wrong, for a program.
    pub code: McpAuthorizationErrorCode,
}

impl McpAuthorizationError {
    fn new(field: &str, code: McpAuthorizationErrorCode, message: impl Into<String>) -> Self {
        Self {
            field: vec!["input".to_owned(), field.to_owned()],
            message: message.into(),
            code,
        }
    }

    fn invalid_client() -> Self {
        Self::new(
            "clientId",
            McpAuthorizationErrorCode::InvalidClient,
            "no client registered this redirect URI",
        )
    }
}

/// An MCP client, as its approval page presents it.
#[derive(Debug, Clone)]
pub struct McpClientObject {
    client: Client,
    redirect_uri: String,
}

#[Object(name = "McpClient")]
impl McpClientObject {
    /// The name the client registered under. Chosen by the client: show it beside
    /// `redirectHost`, which says where the approval goes.
    async fn name(&self) -> &str {
        &self.client.name
    }

    /// The host the approval is sent back to: `claude.ai`, or `localhost` for an application
    /// of this machine.
    async fn redirect_host(&self) -> String {
        redirect_host(&self.redirect_uri)
    }
}

fn registered(
    context: &Context<'_>,
    client_id: &str,
    redirect_uri: &str,
) -> Result<Option<Client>> {
    Ok(sessions(context)?
        .key()
        .client(client_id)
        .filter(|client| redirect_allowed(client, redirect_uri)))
}

/// The client asking to be approved, if `redirectUri` is one it registered.
pub(crate) fn mcp_client(
    context: &Context<'_>,
    client_id: &str,
    redirect_uri: &str,
) -> Result<Option<McpClientObject>> {
    Ok(
        registered(context, client_id, redirect_uri)?.map(|client| McpClientObject {
            client,
            redirect_uri: redirect_uri.to_owned(),
        }),
    )
}

/// A client registering itself (RFC 7591).
#[derive(Debug, InputObject)]
pub struct RegisterMcpClientInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// What the client calls itself, cut to 64 characters. Left out, `MCP client`.
    pub client_name: Option<String>,
    /// Where codes may be sent: 1 to 8 https addresses, or http ones on the loopback, whose
    /// port is then the client's to choose at each sign-in.
    pub redirect_uris: Vec<String>,
}

/// What `registerMcpClient` did.
#[derive(Debug, SimpleObject)]
pub struct RegisterMcpClientPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// The client's identifier, which carries its registration: nothing is stored. Null when
    /// it was refused.
    pub client_id: Option<String>,
    /// The name registered, as cut.
    pub client_name: Option<String>,
    /// The redirect URIs registered.
    pub redirect_uris: Vec<String>,
    /// Why it was refused. Empty when it was not.
    pub user_errors: Vec<McpAuthorizationError>,
}

pub(crate) fn register_mcp_client(
    context: &Context<'_>,
    input: RegisterMcpClientInput,
) -> Result<RegisterMcpClientPayload> {
    let refused = |error| RegisterMcpClientPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        client_id: None,
        client_name: None,
        redirect_uris: Vec::new(),
        user_errors: vec![error],
    };
    let client = match checked_client(input.client_name.as_deref(), &input.redirect_uris) {
        Ok(client) => client,
        Err(error @ RegistrationError::RedirectUriCount) => {
            return Ok(refused(McpAuthorizationError::new(
                "redirectUris",
                McpAuthorizationErrorCode::RedirectUriCount,
                error.to_string(),
            )))
        }
        Err(error @ RegistrationError::RedirectUri(_)) => {
            return Ok(refused(McpAuthorizationError::new(
                "redirectUris",
                McpAuthorizationErrorCode::InvalidRedirectUri,
                error.to_string(),
            )))
        }
    };
    let client_id = sessions(context)?
        .key()
        .sign_client(&client)
        .map_err(|error| async_graphql::Error::new(error.to_string()))?;
    Ok(RegisterMcpClientPayload {
        client_mutation_id: input.client_mutation_id,
        client_id: Some(client_id),
        client_name: Some(client.name),
        redirect_uris: client.redirect_uris,
        user_errors: Vec::new(),
    })
}

/// The caller's answer to a client asking for access, with the authorization request's own
/// parameters.
#[derive(Debug, InputObject)]
pub struct AnswerMcpClientInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// The request's `client_id`.
    pub client_id: String,
    /// The request's `redirect_uri`.
    pub redirect_uri: String,
    /// The request's `state`, handed back to the client as it came.
    pub state: Option<String>,
    /// The request's `code_challenge`. Required to approve.
    pub code_challenge: Option<String>,
    /// The request's `code_challenge_method`: `S256`, the one accepted.
    pub code_challenge_method: Option<String>,
}

/// Where the caller's browser goes next.
#[derive(Debug, SimpleObject)]
pub struct AnswerMcpClientPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// The client's redirect URI with the code, or with the refusal: what to open. Null when
    /// nothing may be sent to it.
    pub redirect_to: Option<String>,
    /// Why nothing may be sent. Empty when something is.
    pub user_errors: Vec<McpAuthorizationError>,
}

/// `uri` with these parameters added to its query.
fn with_query(uri: &str, pairs: &[(&str, &str)]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        query.append_pair(name, value);
    }
    let separator = if uri.contains('?') { '&' } else { '?' };
    format!("{uri}{separator}{}", query.finish())
}

fn with_state<'a>(pairs: &mut Vec<(&'a str, &'a str)>, state: Option<&'a str>) {
    if let Some(state) = state {
        pairs.push(("state", state));
    }
}

/// Approves a client for the caller: a code good once for a minute goes back to it. The caller's
/// MCP connection must be on: switching it on is an owner's to decide, approving a client the
/// user's.
pub(crate) async fn approve_mcp_client(
    context: &Context<'_>,
    input: AnswerMcpClientInput,
) -> Result<AnswerMcpClientPayload> {
    let caller = require_caller(context)?;
    let answer = |redirect_to, user_errors| AnswerMcpClientPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        redirect_to,
        user_errors,
    };
    let Some(client) = registered(context, &input.client_id, &input.redirect_uri)? else {
        return Ok(answer(None, vec![McpAuthorizationError::invalid_client()]));
    };
    let challenge = input
        .code_challenge
        .as_deref()
        .filter(|challenge| is_challenge(challenge));
    let Some(challenge) =
        challenge.filter(|_| input.code_challenge_method.as_deref() == Some(S256))
    else {
        // The address is the client's: the refusal goes there, as OAuth's do.
        let mut pairs = vec![
            ("error", "invalid_request"),
            ("error_description", "PKCE with S256 is required"),
        ];
        with_state(&mut pairs, input.state.as_deref());
        return Ok(answer(
            Some(with_query(&input.redirect_uri, &pairs)),
            vec![McpAuthorizationError::new(
                "codeChallenge",
                McpAuthorizationErrorCode::InvalidChallenge,
                "PKCE with S256 is required",
            )],
        ));
    };
    let api = context.data::<ApiContext>()?;
    let connected = api
        .access
        .extensions(caller.user)
        .await?
        .iter()
        .any(|connection| connection.extension == Extension::Mcp && connection.enabled);
    if !connected {
        let description = "an owner has not switched this user's MCP extension on";
        let mut pairs = vec![
            ("error", "access_denied"),
            ("error_description", description),
        ];
        with_state(&mut pairs, input.state.as_deref());
        return Ok(answer(
            Some(with_query(&input.redirect_uri, &pairs)),
            vec![McpAuthorizationError {
                field: Vec::new(),
                message: description.to_owned(),
                code: McpAuthorizationErrorCode::ExtensionDisabled,
            }],
        ));
    }
    let now = now_epoch();
    let code = sessions(context)?.codes().issue(
        Approval {
            user: caller.user,
            client_id: input.client_id.clone(),
            client_name: client.name,
            redirect_uri: input.redirect_uri.clone(),
            code_challenge: challenge.to_owned(),
        },
        now,
    );
    let mut pairs = vec![("code", code.as_str())];
    with_state(&mut pairs, input.state.as_deref());
    Ok(answer(
        Some(with_query(&input.redirect_uri, &pairs)),
        Vec::new(),
    ))
}

/// Declines a client: it is told the caller refused.
pub(crate) fn decline_mcp_client(
    context: &Context<'_>,
    input: AnswerMcpClientInput,
) -> Result<AnswerMcpClientPayload> {
    require_caller(context)?;
    if registered(context, &input.client_id, &input.redirect_uri)?.is_none() {
        return Ok(AnswerMcpClientPayload {
            client_mutation_id: input.client_mutation_id,
            redirect_to: None,
            user_errors: vec![McpAuthorizationError::invalid_client()],
        });
    }
    let mut pairs = vec![("error", "access_denied")];
    with_state(&mut pairs, input.state.as_deref());
    Ok(AnswerMcpClientPayload {
        redirect_to: Some(with_query(&input.redirect_uri, &pairs)),
        client_mutation_id: input.client_mutation_id,
        user_errors: Vec::new(),
    })
}

/// How a client asks for tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum McpGrantType {
    /// A code from an approval, with its PKCE verifier.
    AuthorizationCode,
    /// A refresh token, which is replaced.
    RefreshToken,
}

/// A token request, as the token endpoint receives it.
#[derive(Debug, InputObject)]
pub struct ExchangeMcpTokenInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// How the client asks.
    pub grant_type: McpGrantType,
    /// The client's identifier, as `registerMcpClient` gave it.
    pub client_id: String,
    /// For a code: the code.
    #[graphql(secret)]
    pub code: Option<String>,
    /// For a code: the verifier of the challenge the approval was asked with.
    #[graphql(secret)]
    pub code_verifier: Option<String>,
    /// For a code: the redirect URI the approval was asked with.
    pub redirect_uri: Option<String>,
    /// For a refresh: the refresh token.
    #[graphql(secret)]
    pub refresh_token: Option<String>,
}

/// Why a token request was refused, as RFC 6749 names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum McpTokenErrorCode {
    /// A parameter is missing.
    InvalidRequest,
    /// The code or refresh token is unknown, used, expired, revoked or another client's, or
    /// the verifier does not answer the challenge.
    InvalidGrant,
}

/// What `exchangeMcpToken` did. Either the tokens or `error`.
#[derive(Debug, SimpleObject)]
pub struct ExchangeMcpTokenPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// What `/mcp` takes as `Authorization: Bearer`, good for `expiresIn` seconds.
    pub access_token: Option<String>,
    /// What buys the next pair, once: it is replaced by every exchange.
    pub refresh_token: Option<String>,
    /// How long the access token is good, in seconds.
    pub expires_in: Option<i32>,
    /// Why no token was given.
    pub error: Option<McpTokenErrorCode>,
}

pub(crate) async fn exchange_mcp_token(
    context: &Context<'_>,
    input: ExchangeMcpTokenInput,
) -> Result<ExchangeMcpTokenPayload> {
    let api = context.data::<ApiContext>()?;
    let sessions = sessions(context)?;
    let now = now_epoch();
    // The client's signature is not checked again: a code and a refresh token are bound to
    // their client by what storage compared, and a restart without a fixed key must not end
    // the grants storage still holds.
    let outcome = {
        match input.grant_type {
            McpGrantType::AuthorizationCode => match (
                input.code.as_deref(),
                input.code_verifier.as_deref(),
                input.redirect_uri.as_deref(),
            ) {
                (Some(code), Some(code_verifier), Some(redirect_uri)) => {
                    klapz_core::oauth::redeem_code(
                        api.access.as_ref(),
                        sessions.key(),
                        sessions.codes(),
                        CodeExchange {
                            code,
                            code_verifier,
                            client_id: &input.client_id,
                            redirect_uri,
                        },
                        now,
                    )
                    .await
                }
                _ => Err(OAuthError::InvalidRequest),
            },
            McpGrantType::RefreshToken => match input.refresh_token.as_deref() {
                Some(refresh_token) => {
                    klapz_core::oauth::refresh(
                        api.access.as_ref(),
                        sessions.key(),
                        refresh_token,
                        &input.client_id,
                        now,
                    )
                    .await
                }
                None => Err(OAuthError::InvalidRequest),
            },
        }
    };
    let refused = |error| ExchangeMcpTokenPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        access_token: None,
        refresh_token: None,
        expires_in: None,
        error: Some(error),
    };
    match outcome {
        Ok(Tokens {
            access_token,
            refresh_token,
            expires_in,
        }) => Ok(ExchangeMcpTokenPayload {
            client_mutation_id: input.client_mutation_id,
            access_token: Some(access_token),
            refresh_token: Some(refresh_token),
            expires_in: i32::try_from(expires_in).ok(),
            error: None,
        }),
        Err(OAuthError::InvalidGrant) => Ok(refused(McpTokenErrorCode::InvalidGrant)),
        Err(OAuthError::InvalidRequest) => Ok(refused(McpTokenErrorCode::InvalidRequest)),
        Err(error @ (OAuthError::Signing(_) | OAuthError::Access(_))) => {
            Err(async_graphql::Error::new(error.to_string()))
        }
    }
}
