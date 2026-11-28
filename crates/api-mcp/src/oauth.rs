//! The OAuth 2.1 endpoints an MCP client signs its user in through, bound onto the official
//! API as every endpoint is: registration, the token exchange and what the approval page shows
//! are GraphQL operations run in process.
//!
//! Discovery follows the MCP authorization spec: `/mcp` answers `401` naming its protected
//! resource metadata (RFC 9728), which names this server as its authorization server, whose
//! metadata (RFC 8414) names the endpoints. A client registers (RFC 7591), sends its user's
//! browser to `/oauth/authorize`, which hands the request to the web client's approval page,
//! and redeems the code at `/oauth/token`. Only public clients and PKCE with S256.

use std::sync::Arc;

use async_graphql::{Request, Variables};
use axum::extract::{RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use klapz_api::{in_process, ApiSchema, Sessions};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::PATH;

pub const PROTECTED_RESOURCE: &str = "/.well-known/oauth-protected-resource";
pub const PROTECTED_RESOURCE_OF_MCP: &str = "/.well-known/oauth-protected-resource/mcp";
pub const AUTHORIZATION_SERVER: &str = "/.well-known/oauth-authorization-server";
pub const REGISTER: &str = "/oauth/register";
pub const AUTHORIZE: &str = "/oauth/authorize";
pub const TOKEN: &str = "/oauth/token";

/// The web client's approval page, which signs the user in if need be and asks it.
const APPROVAL_PAGE: &str = "/web/oauth/authorize";

/// The endpoints a client reaches before it holds a token.
pub(crate) const PUBLIC_PATHS: [&str; 6] = [
    PROTECTED_RESOURCE,
    PROTECTED_RESOURCE_OF_MCP,
    AUTHORIZATION_SERVER,
    REGISTER,
    AUTHORIZE,
    TOKEN,
];

#[derive(Clone)]
pub(crate) struct OAuthState {
    pub(crate) schema: ApiSchema,
    pub(crate) sessions: Arc<Sessions>,
}

/// The address this server was reached at, as the client sees it: what every metadata
/// document names, so that the issuer and the endpoints agree with the URL fetched.
///
/// The server speaks plain HTTP; a proxy or tunnel that terminates TLS in front of it says so
/// with `X-Forwarded-Proto`, as Cloudflare's do. A `Host` that is not a host is replaced, so
/// that nothing a client sends can break out of a header or a quoted string.
pub fn public_base(headers: &HeaderMap) -> String {
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
    };
    let host = first("x-forwarded-host")
        .or_else(|| first(header::HOST.as_str()))
        .filter(|host| {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".-:[]".contains(&byte))
        })
        .unwrap_or("localhost");
    let scheme = match first("x-forwarded-proto") {
        Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    format!("{scheme}://{host}")
}

/// What `/mcp` answers a request without a valid token: where to learn how to get one.
pub fn unauthorized(headers: &HeaderMap) -> Response {
    let challenge = format!(
        "Bearer resource_metadata=\"{}{PROTECTED_RESOURCE_OF_MCP}\"",
        public_base(headers)
    );
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

pub(crate) async fn protected_resource(headers: HeaderMap) -> Json<Value> {
    let base = public_base(&headers);
    Json(json!({
        "resource": format!("{base}{PATH}"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [klapz_core::oauth::SCOPE],
        "resource_name": "klapz",
    }))
}

pub(crate) async fn authorization_server(headers: HeaderMap) -> Json<Value> {
    let base = public_base(&headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}{AUTHORIZE}"),
        "token_endpoint": format!("{base}{TOKEN}"),
        "registration_endpoint": format!("{base}{REGISTER}"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": [klapz_core::oauth::SCOPE],
    }))
}

/// The authorization request goes to the web client's page as it came: the page reads it, signs
/// the user in, and asks the official API to approve or decline.
pub(crate) async fn authorize(RawQuery(query): RawQuery) -> Redirect {
    match query {
        Some(query) => Redirect::to(&format!("{APPROVAL_PAGE}?{query}")),
        None => Redirect::to(APPROVAL_PAGE),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Registration {
    #[serde(default)]
    redirect_uris: Vec<String>,
    client_name: Option<String>,
}

const REGISTER_CLIENT: &str = "mutation($input: RegisterMcpClientInput!) {
    registerMcpClient(input: $input) {
        clientId clientName redirectUris userErrors { code message }
    }
}";

#[derive(Debug, Deserialize)]
struct Registered {
    #[serde(rename = "registerMcpClient")]
    payload: RegisteredPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisteredPayload {
    client_id: Option<String>,
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    user_errors: Vec<UserError>,
}

#[derive(Debug, Deserialize)]
struct UserError {
    code: String,
    message: String,
}

/// RFC 7591. Every client is registered as a public one, whatever it asked for, as the spec
/// lets a server decide: there is no secret to keep.
pub(crate) async fn register(
    State(state): State<OAuthState>,
    Json(registration): Json<Registration>,
) -> Response {
    let request = Request::new(REGISTER_CLIENT)
        .variables(Variables::from_json(json!({ "input": {
            "clientName": registration.client_name,
            "redirectUris": registration.redirect_uris,
        }})))
        .data(Arc::clone(&state.sessions));
    let payload = match in_process::execute::<Registered>(&state.schema, request).await {
        Ok(registered) => registered.payload,
        Err(error) => return server_error(&error),
    };
    if let Some(error) = payload.user_errors.first() {
        let code = if error.code == "INVALID_REDIRECT_URI" {
            "invalid_redirect_uri"
        } else {
            "invalid_client_metadata"
        };
        return oauth_error(StatusCode::BAD_REQUEST, code, &error.message);
    }
    (
        StatusCode::CREATED,
        no_store(),
        Json(json!({
            "client_id": payload.client_id,
            "client_name": payload.client_name,
            "redirect_uris": payload.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "scope": klapz_core::oauth::SCOPE,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct TokenRequest {
    grant_type: String,
    client_id: Option<String>,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    refresh_token: Option<String>,
}

const EXCHANGE_TOKEN: &str = "mutation($input: ExchangeMcpTokenInput!) {
    exchangeMcpToken(input: $input) { accessToken refreshToken expiresIn error }
}";

#[derive(Debug, Deserialize)]
struct Exchanged {
    #[serde(rename = "exchangeMcpToken")]
    payload: ExchangedPayload,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangedPayload {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    error: Option<String>,
}

/// RFC 6749 §4.1.3 and §6, with PKCE: a form in, JSON out, never cached.
pub(crate) async fn token(
    State(state): State<OAuthState>,
    Form(request): Form<TokenRequest>,
) -> Response {
    let grant_type = match request.grant_type.as_str() {
        "authorization_code" => "AUTHORIZATION_CODE",
        "refresh_token" => "REFRESH_TOKEN",
        _ => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "the grant types are authorization_code and refresh_token",
            )
        }
    };
    let Some(client_id) = request.client_id else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "client_id is required",
        );
    };
    let exchange = Request::new(EXCHANGE_TOKEN)
        .variables(Variables::from_json(json!({ "input": {
            "grantType": grant_type,
            "clientId": client_id,
            "code": request.code,
            "codeVerifier": request.code_verifier,
            "redirectUri": request.redirect_uri,
            "refreshToken": request.refresh_token,
        }})))
        .data(Arc::clone(&state.sessions));
    let payload = match in_process::execute::<Exchanged>(&state.schema, exchange).await {
        Ok(exchanged) => exchanged.payload,
        Err(error) => return server_error(&error),
    };
    match (payload.error.as_deref(), payload.access_token) {
        (None, Some(access_token)) => (
            no_store(),
            Json(json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": payload.expires_in,
                "refresh_token": payload.refresh_token,
                "scope": klapz_core::oauth::SCOPE,
            })),
        )
            .into_response(),
        (Some("INVALID_REQUEST"), _) => oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "a parameter of this grant type is missing",
        ),
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the code or refresh token is invalid, expired or revoked",
        ),
    }
}

fn no_store() -> [(header::HeaderName, &'static str); 2] {
    [
        (header::CACHE_CONTROL, "no-store"),
        (header::PRAGMA, "no-cache"),
    ]
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        no_store(),
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

fn server_error(error: &in_process::InProcessError) -> Response {
    tracing::error!(%error, "an OAuth endpoint's operation failed");
    oauth_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "the server could not answer",
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn the_base_is_the_address_the_client_used() {
        assert_eq!(
            public_base(&headers(&[("host", "127.0.0.1:32500")])),
            "http://127.0.0.1:32500"
        );
        assert_eq!(
            public_base(&headers(&[
                ("host", "localhost:32500"),
                ("x-forwarded-host", "media.example.org"),
                ("x-forwarded-proto", "https"),
            ])),
            "https://media.example.org"
        );
        assert_eq!(
            public_base(&headers(&[("host", "evil\"; x=\"")])),
            "http://localhost"
        );
    }
}
