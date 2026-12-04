//! The authorization server MCP clients sign a user in through: OAuth 2.1's authorization code
//! with PKCE, and rotating refresh tokens.
//!
//! What it takes, and nothing more: a client registers itself (RFC 7591) and is answered a
//! `client_id` that carries its registration, signed, so that registering stores nothing; a
//! user approves it, which yields a code good once for a minute; the code, with the verifier of
//! its challenge, buys an access token good for an hour and a refresh token. Each grant is a
//! device of the user's MCP connection, listed and forgotten as Jellyfin's are, and keeps the
//! digest of its refresh token: spending one replaces it, and presenting the one replaced, which
//! only a thief or a confused client does, forgets the grant.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use jsonwebtoken::{Algorithm, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::access::{
    new_device_id, new_token, open_device, token_digest, AccessError, AccessRepository, Extension,
    ExtensionDevice, Grant, Rotation,
};
use crate::account::SessionKey;
use crate::ids::UserId;

/// How long an access token opens the MCP surface.
pub const ACCESS_TOKEN_LIFETIME_SECONDS: i64 = 60 * 60;

/// How long a refresh token stays good unspent: a client that does not come back in that time
/// is signed in again.
pub const REFRESH_TOKEN_LIFETIME_SECONDS: i64 = 90 * 24 * 60 * 60;

/// How long a code waits for its client, which redeems it at once.
pub const CODE_LIFETIME_SECONDS: i64 = 60;

/// The one scope: everything the user can do, as on the official API.
pub const SCOPE: &str = "mcp";

/// What a client may name itself, and how many addresses it may be sent back to.
const CLIENT_NAME_LENGTH: usize = 64;
const REDIRECT_URIS: usize = 8;
const REDIRECT_URI_LENGTH: usize = 512;

/// The client a registration describes when it names none.
const UNNAMED_CLIENT: &str = "MCP client";

const CLIENT_ISSUER: &str = "klapz/mcp-client";
const ACCESS_ISSUER: &str = "klapz/mcp-access";

/// A client, as it registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Client {
    pub name: String,
    pub redirect_uris: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    #[error("a client names 1 to {REDIRECT_URIS} redirect URIs")]
    RedirectUriCount,
    #[error("`{0}` is neither an https address nor one on this machine's loopback")]
    RedirectUri(String),
}

/// A registration checked: its name trimmed and cut, every address one a code may be sent to.
///
/// # Errors
///
/// [`RegistrationError`] naming the first address refused.
pub fn checked_client(
    name: Option<&str>,
    redirect_uris: &[String],
) -> Result<Client, RegistrationError> {
    if redirect_uris.is_empty() || redirect_uris.len() > REDIRECT_URIS {
        return Err(RegistrationError::RedirectUriCount);
    }
    if let Some(refused) = redirect_uris.iter().find(|uri| !is_redirect_uri(uri)) {
        return Err(RegistrationError::RedirectUri(refused.clone()));
    }
    let name = name.map(str::trim).filter(|name| !name.is_empty());
    let name: String = name
        .unwrap_or(UNNAMED_CLIENT)
        .chars()
        .filter(|character| !character.is_control())
        .take(CLIENT_NAME_LENGTH)
        .collect();
    Ok(Client {
        name,
        redirect_uris: redirect_uris.to_vec(),
    })
}

/// An address a code may be sent to: https, or plain http to the loopback, where a native
/// client listens (RFC 8252); no fragment, and no credentials an address bar would hide.
fn is_redirect_uri(uri: &str) -> bool {
    if uri.len() > REDIRECT_URI_LENGTH || uri.contains('#') || uri.chars().any(char::is_whitespace)
    {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    match scheme {
        "https" => true,
        "http" => loopback_host(authority).is_some(),
        _ => false,
    }
}

/// The host of a loopback authority, its port left out.
fn loopback_host(authority: &str) -> Option<&str> {
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next()?,
        None => authority.split(':').next()?,
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1").then_some(host)
}

/// Whether a code may be sent to `uri` for this client: one of its addresses exactly, except
/// that on the loopback the port is the client's to choose at each sign-in (RFC 8252 §7.3).
pub fn redirect_allowed(client: &Client, uri: &str) -> bool {
    client.redirect_uris.iter().any(|registered| {
        registered == uri
            || match (
                without_loopback_port(registered),
                without_loopback_port(uri),
            ) {
                (Some(registered), Some(asked)) => registered == asked,
                _ => false,
            }
    })
}

/// A loopback address with its port taken out; `None` for any other.
fn without_loopback_port(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("http://")?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = loopback_host(authority)?;
    Some(format!("http://{host}{path}"))
}

/// Whether a PKCE verifier answers its S256 challenge. A verifier is 43 to 128 unreserved
/// characters (RFC 7636 §4.1).
pub fn verifier_matches(verifier: &str, challenge: &str) -> bool {
    let well_formed = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte));
    well_formed && URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge
}

/// Whether a challenge can be one: the 43 characters of a SHA-256 in base64url.
pub fn is_challenge(challenge: &str) -> bool {
    challenge.len() == 43
        && challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[derive(Debug, Serialize, Deserialize)]
struct ClientClaims {
    iss: String,
    /// Drawn per registration, so that two clients registering alike are two clients, and a
    /// refresh token bound to one is not the other's.
    jti: String,
    name: String,
    redirect_uris: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AccessClaims {
    iss: String,
    sub: String,
    /// The grant, a device of the user's MCP connection.
    grant: String,
    iat: i64,
    exp: i64,
}

impl SessionKey {
    /// The `client_id` a registration is answered: the registration itself, signed.
    ///
    /// # Errors
    ///
    /// What the signer reports, which for HMAC is nothing in practice.
    pub fn sign_client(&self, client: &Client) -> Result<String, jsonwebtoken::errors::Error> {
        let claims = ClientClaims {
            iss: CLIENT_ISSUER.to_owned(),
            jti: new_device_id(),
            name: client.name.clone(),
            redirect_uris: client.redirect_uris.clone(),
        };
        jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
    }

    /// The client a `client_id` registered, if this key signed it.
    pub fn client(&self, client_id: &str) -> Option<Client> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        validation.set_required_spec_claims(&["iss"]);
        validation.set_issuer(&[CLIENT_ISSUER]);
        let claims = jsonwebtoken::decode::<ClientClaims>(client_id, &self.decoding, &validation)
            .ok()?
            .claims;
        Some(Client {
            name: claims.name,
            redirect_uris: claims.redirect_uris,
        })
    }

    fn sign_access(&self, user: UserId, grant: &str, now: i64) -> Result<String, OAuthError> {
        let claims = AccessClaims {
            iss: ACCESS_ISSUER.to_owned(),
            sub: user.get().to_string(),
            grant: grant.to_owned(),
            iat: now,
            exp: now + ACCESS_TOKEN_LIFETIME_SECONDS,
        };
        jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|error| OAuthError::Signing(error.to_string()))
    }

    /// The user and grant an access token names, if this key signed it and it has not
    /// expired at `now`. Whether the grant still stands is storage's to say.
    pub fn access(&self, token: &str, now: i64) -> Option<(UserId, String)> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        validation.set_required_spec_claims(&["exp", "sub", "iss"]);
        validation.set_issuer(&[ACCESS_ISSUER]);
        let claims = jsonwebtoken::decode::<AccessClaims>(token, &self.decoding, &validation)
            .ok()?
            .claims;
        if claims.exp <= now {
            return None;
        }
        Some((UserId::new(claims.sub.parse().ok()?), claims.grant))
    }
}

/// A user's approval of a client, waiting for the client to redeem its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub user: UserId,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub code_challenge: String,
}

/// The codes approvals are redeemed with, kept in memory: a code lives a minute, and a server
/// restarting in that minute asks its user to approve again.
#[derive(Debug, Default)]
pub struct AuthorizationCodes {
    issued: Mutex<HashMap<String, (Approval, i64)>>,
}

impl AuthorizationCodes {
    pub fn issue(&self, approval: Approval, now: i64) -> String {
        let code = new_token();
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        issued.retain(|_, (_, expires)| *expires > now);
        issued.insert(token_digest(&code), (approval, now + CODE_LIFETIME_SECONDS));
        code
    }

    /// The approval a code stands for, used up whether it is still good or not.
    fn redeem(&self, code: &str, now: i64) -> Option<Approval> {
        self.issued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&token_digest(code))
            .and_then(|(approval, expires)| (expires > now).then_some(approval))
    }
}

/// What the token endpoint hands a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
}

/// Why a token request was refused, in RFC 6749's terms.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// The code or refresh token is unknown, used, expired, another client's, or the verifier
    /// does not answer its challenge.
    #[error("the grant is invalid, expired or revoked")]
    InvalidGrant,
    #[error("the request misses a parameter or holds a malformed one")]
    InvalidRequest,
    #[error("an access token could not be signed: {0}")]
    Signing(String),
    #[error(transparent)]
    Access(#[from] AccessError),
}

/// What a code is redeemed with.
#[derive(Debug, Clone, Copy)]
pub struct CodeExchange<'a> {
    pub code: &'a str,
    pub code_verifier: &'a str,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
}

/// Redeems a code for a first pair of tokens, which opens a grant on the user's MCP
/// connection.
///
/// # Errors
///
/// [`OAuthError::InvalidGrant`] for anything about the code, the client or the verifier that
/// does not hold, the connection switched off since included.
pub async fn redeem_code(
    access: &dyn AccessRepository,
    key: &SessionKey,
    codes: &AuthorizationCodes,
    exchange: CodeExchange<'_>,
    now: i64,
) -> Result<Tokens, OAuthError> {
    let approval = codes
        .redeem(exchange.code, now)
        .ok_or(OAuthError::InvalidGrant)?;
    let answers = approval.client_id == exchange.client_id
        && approval.redirect_uri == exchange.redirect_uri
        && verifier_matches(exchange.code_verifier, &approval.code_challenge);
    if !answers {
        return Err(OAuthError::InvalidGrant);
    }
    let device = ExtensionDevice {
        id: new_device_id(),
        name: approval.client_name,
        client: redirect_host(&approval.redirect_uri),
        client_version: String::new(),
    };
    let refresh_token = new_token();
    match access
        .open_grant(
            approval.user,
            Extension::Mcp,
            &device,
            &token_digest(exchange.client_id),
            &token_digest(&refresh_token),
            now,
        )
        .await
    {
        Ok(()) => {}
        Err(AccessError::NotConnected) => return Err(OAuthError::InvalidGrant),
        Err(error) => return Err(error.into()),
    }
    Ok(Tokens {
        access_token: key.sign_access(approval.user, &device.id, now)?,
        refresh_token,
        expires_in: ACCESS_TOKEN_LIFETIME_SECONDS,
    })
}

/// Spends a refresh token for a new pair. A token spent already forgets its grant: either it
/// was stolen, or its client lost the answer that replaced it, and both sign in again.
///
/// # Errors
///
/// [`OAuthError::InvalidGrant`] for a token that is unknown, spent, expired or another
/// client's, or whose user can no longer use it.
pub async fn refresh(
    access: &dyn AccessRepository,
    key: &SessionKey,
    refresh_token: &str,
    client_id: &str,
    now: i64,
) -> Result<Tokens, OAuthError> {
    let replacement = new_token();
    let rotation = access
        .rotate_grant(
            Extension::Mcp,
            &token_digest(client_id),
            &token_digest(refresh_token),
            &token_digest(&replacement),
            now - REFRESH_TOKEN_LIFETIME_SECONDS,
            now,
        )
        .await?;
    let Rotation::Rotated { user, grant } = rotation else {
        if rotation == Rotation::Reused {
            tracing::warn!("a spent MCP refresh token was presented: its grant is forgotten");
        }
        return Err(OAuthError::InvalidGrant);
    };
    if access
        .device_grant(Extension::Mcp, user, &grant)
        .await?
        .is_none()
    {
        return Err(OAuthError::InvalidGrant);
    }
    Ok(Tokens {
        access_token: key.sign_access(user, &grant, now)?,
        refresh_token: replacement,
        expires_in: ACCESS_TOKEN_LIFETIME_SECONDS,
    })
}

/// What an access token opens at `now`: its user's rights, while its grant stands, the
/// connection is on and the user active. The grant's use is recorded.
///
/// # Errors
///
/// A storage failure.
pub async fn grant_of_access(
    access: &dyn AccessRepository,
    key: &SessionKey,
    token: &str,
    now: i64,
) -> Result<Option<Grant>, AccessError> {
    match key.access(token, now) {
        Some((user, grant)) => open_device(access, Extension::Mcp, user, &grant, now).await,
        None => Ok(None),
    }
}

/// The host a client sends its codes to, which tells a person which application it is:
/// `claude.ai`, `localhost`.
pub fn redirect_host(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default().to_owned(),
        None => authority.split(':').next().unwrap_or_default().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn uris(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_client_registers_https_and_loopback_addresses_only() {
        let client = checked_client(
            Some("  Claude\n "),
            &uris(&[
                "https://claude.ai/api/mcp/auth_callback",
                "http://localhost/callback",
            ]),
        )
        .unwrap();
        assert_eq!(client.name, "Claude");
        for refused in [
            "http://claude.ai/callback",
            "https://claude.ai/callback#fragment",
            "https://user@claude.ai/callback",
            "javascript:alert(1)",
            "claude://callback",
            "http://192.168.1.2/callback",
        ] {
            assert_eq!(
                checked_client(None, &uris(&[refused])),
                Err(RegistrationError::RedirectUri(refused.to_owned())),
                "{refused}"
            );
        }
        assert_eq!(
            checked_client(None, &[]),
            Err(RegistrationError::RedirectUriCount)
        );
        assert_eq!(
            checked_client(None, &uris(&["http://[::1]:8080/cb"]))
                .unwrap()
                .name,
            UNNAMED_CLIENT
        );
    }

    #[test]
    fn a_loopback_address_matches_on_any_port_and_others_exactly() {
        let client = checked_client(
            None,
            &uris(&[
                "https://claude.ai/api/mcp/auth_callback",
                "http://127.0.0.1/callback",
            ]),
        )
        .unwrap();
        assert!(redirect_allowed(
            &client,
            "https://claude.ai/api/mcp/auth_callback"
        ));
        assert!(redirect_allowed(&client, "http://127.0.0.1:53682/callback"));
        assert!(!redirect_allowed(&client, "http://127.0.0.1:53682/other"));
        assert!(!redirect_allowed(
            &client,
            "http://localhost:53682/callback"
        ));
        assert!(!redirect_allowed(
            &client,
            "https://claude.ai/api/mcp/auth_callback/x"
        ));
        assert!(!redirect_allowed(
            &client,
            "https://evil.example/api/mcp/auth_callback"
        ));
    }

    #[test]
    fn a_verifier_answers_its_s256_challenge() {
        // RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(is_challenge(challenge));
        assert!(verifier_matches(verifier, challenge));
        assert!(!verifier_matches(&verifier.replace('d', "e"), challenge));
        assert!(!verifier_matches("short", challenge));
    }

    #[test]
    fn a_client_id_carries_its_registration_and_a_token_its_grant() {
        let key = SessionKey::generate();
        let client = checked_client(Some("Claude"), &uris(&["https://claude.ai/cb"])).unwrap();
        let client_id = key.sign_client(&client).unwrap();
        assert_eq!(key.client(&client_id), Some(client));
        assert_eq!(SessionKey::generate().client(&client_id), None);

        let token = key.sign_access(UserId::new(4), "g1", 100).unwrap();
        assert_eq!(
            key.access(&token, 100),
            Some((UserId::new(4), "g1".to_owned()))
        );
        assert_eq!(
            key.access(&token, 100 + ACCESS_TOKEN_LIFETIME_SECONDS),
            None
        );
        // Neither stands for the other, nor a session for either.
        assert_eq!(key.access(&client_id, 100), None);
        assert_eq!(key.client(&token), None);
        let session = key.issue(UserId::new(4), 100).unwrap();
        assert_eq!(key.access(&session, 100), None);
        assert_eq!(key.verify(&token, 100), None);
    }

    #[test]
    fn a_code_is_redeemed_once_within_its_minute() {
        let codes = AuthorizationCodes::default();
        let approval = Approval {
            user: UserId::new(1),
            client_id: "c".to_owned(),
            client_name: "Claude".to_owned(),
            redirect_uri: "https://claude.ai/cb".to_owned(),
            code_challenge: "x".to_owned(),
        };
        let code = codes.issue(approval.clone(), 0);
        assert_eq!(codes.redeem(&code, 59), Some(approval.clone()));
        assert_eq!(codes.redeem(&code, 59), None);
        let late = codes.issue(approval, 0);
        assert_eq!(codes.redeem(&late, CODE_LIFETIME_SECONDS), None);
    }

    #[test]
    fn the_host_names_the_client() {
        assert_eq!(
            redirect_host("https://claude.ai/api/mcp/auth_callback"),
            "claude.ai"
        );
        assert_eq!(redirect_host("http://127.0.0.1:3118/callback"), "127.0.0.1");
        assert_eq!(redirect_host("http://[::1]:3118/callback"), "::1");
    }
}
