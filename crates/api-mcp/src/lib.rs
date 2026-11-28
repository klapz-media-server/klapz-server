//! The Model Context Protocol surface, at `/mcp`: an assistant's client reading the official
//! API's schema and running operations on it as a user, signed in through OAuth.
//!
//! A third adapter beside Plex's and Jellyfin's, held to their rule: it depends on `api` and
//! `core`'s types only, and its one source is the GraphQL schema, executed in process. Where
//! they translate another server's protocol, this one hands the schema itself over, in three
//! tools: `introspect_schema`, `execute_query` (read-only) and `execute_mutation`.
//!
//! The protocol is rmcp's, the official SDK, over Streamable HTTP served statelessly with JSON
//! answers. The server's authentication takes an OAuth access token alone there, as
//! `Authorization: Bearer`; the authorization server is in [`oauth`].

pub mod catalog;
pub mod oauth;
pub mod tools;

use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use klapz_api::{ApiSchema, Sessions};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

pub use catalog::CatalogError;
pub use oauth::unauthorized;

use crate::catalog::SchemaCatalog;
use crate::oauth::OAuthState;
use crate::tools::KlapzMcp;

/// Where the MCP surface is mounted.
pub const PATH: &str = "/mcp";

/// Whether a path is one of the OAuth endpoints a client reaches before it holds a token.
pub fn is_public(path: &str) -> bool {
    oauth::PUBLIC_PATHS.contains(&path)
}

/// The surface and its authorization server, with the schema read into its catalog once.
///
/// # Errors
///
/// [`CatalogError`] when the schema's SDL does not parse.
pub fn router(schema: ApiSchema, sessions: Arc<Sessions>) -> Result<Router, CatalogError> {
    let catalog = Arc::new(SchemaCatalog::new(&schema)?);
    let server = KlapzMcp::new(schema.clone(), Arc::clone(&sessions), catalog);
    // Stateless: every call carries its token and nothing is kept between them. The server's
    // authentication stands in for rmcp's loopback-only `Host` check; a browser page has no
    // business here, so any `Origin` is refused.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .disable_allowed_hosts()
        .enforce_origin_validation();
    let mcp = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let oauth = Router::new()
        .route(oauth::PROTECTED_RESOURCE, get(oauth::protected_resource))
        .route(
            oauth::PROTECTED_RESOURCE_OF_MCP,
            get(oauth::protected_resource),
        )
        .route(
            oauth::AUTHORIZATION_SERVER,
            get(oauth::authorization_server),
        )
        .route(oauth::REGISTER, post(oauth::register))
        .route(oauth::AUTHORIZE, get(oauth::authorize))
        .route(oauth::TOKEN, post(oauth::token))
        .with_state(OAuthState { schema, sessions });
    Ok(Router::new().route_service(PATH, mcp).merge(oauth))
}
