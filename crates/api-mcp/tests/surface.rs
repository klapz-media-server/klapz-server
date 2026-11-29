//! The MCP surface driven as a client drives it: JSON-RPC over `POST /mcp` with the caller
//! attached as the server's authentication attaches it, and the OAuth endpoints a client signs
//! its user in through.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use klapz_api::{build_schema, ApiContext, ApiSchema};
use klapz_core::access::{AccessRepository, ServerRole};
use klapz_core::testing::{InMemoryAccess, InMemoryLibrary, InMemoryMetadata};
use klapz_core::Principal;
use serde_json::{json, Value};
use tower::ServiceExt;

/// RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

struct Surface {
    router: Router,
    schema: ApiSchema,
    sessions: Arc<klapz_api::Sessions>,
    alice: Principal,
}

fn surface() -> Surface {
    let access = Arc::new(InMemoryAccess::default());
    let alice = access.add_user("alice", ServerRole::User).unwrap();
    let schema = build_schema(ApiContext {
        capabilities: klapz_core::ServerCapabilities::new(
            klapz_core::ServerIdentity::new("0000000000000000000000000000000000000000", "0.1.0"),
            0,
        ),
        library: Arc::new(InMemoryLibrary::new(Vec::new())),
        metadata: Arc::new(InMemoryMetadata::default()),
        playback: Arc::new(klapz_core::testing::InMemoryPlayback::default()),
        play_queues: Arc::new(klapz_core::testing::InMemoryPlayQueues::default()),
        playlists: Arc::new(klapz_core::testing::InMemoryPlaylists::default()),
        collections: Arc::new(klapz_core::testing::InMemoryCollections::default()),
        access: Arc::clone(&access) as Arc<dyn AccessRepository>,
        directory: Arc::new(klapz_core::testing::StubDirectory::default()),
        watch: Arc::new(klapz_core::testing::InMemoryWatch::default()),
        streams: Arc::new(klapz_core::testing::StubStreams::default()),
        session_locks: Arc::default(),
        settings: Arc::new(klapz_core::testing::InMemorySettings::default()),
        settings_cipher: None,
        translator: None,
        scans: Arc::new(klapz_core::testing::RecordedScans::default()),
        matching: None,
    });
    let sessions = Arc::new(klapz_api::Sessions::new(
        Arc::new(klapz_core::account::SessionKey::generate()),
        true,
    ));
    Surface {
        router: klapz_api_mcp::router(schema.clone(), Arc::clone(&sessions)).unwrap(),
        schema,
        sessions,
        alice: Principal {
            user: alice.id,
            name: "alice".to_owned(),
            role: ServerRole::User,
            libraries: klapz_core::access::LibraryAccess::Only(std::collections::HashMap::new()),
            server_identifier: None,
        },
    }
}

async fn send(
    router: &Router,
    request: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, body)
}

fn rpc(caller: Option<&Principal>, message: &Value) -> Request<Body> {
    let mut request = Request::post(klapz_api_mcp::PATH)
        .header(header::HOST, "media.example.org")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .body(Body::from(message.to_string()))
        .unwrap();
    if let Some(caller) = caller {
        request.extensions_mut().insert(caller.clone());
    }
    request
}

/// Calls a tool as alice; its text, and whether it reported a failure.
async fn call(surface: &Surface, name: &str, arguments: Value) -> (String, bool) {
    let (status, _, reply) = send(
        &surface.router,
        rpc(
            Some(&surface.alice),
            &json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let result = &reply["result"];
    (
        result["content"][0]["text"].as_str().unwrap().to_owned(),
        result["isError"].as_bool().unwrap_or(false),
    )
}

#[tokio::test]
async fn initializing_offers_the_three_tools_with_their_hints() {
    let surface = surface();
    let (status, _, reply) = send(
        &surface.router,
        rpc(
            Some(&surface.alice),
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" },
                },
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["serverInfo"]["name"], "klapz");
    assert!(reply["result"]["capabilities"]["tools"].is_object());

    let (_, _, reply) = send(
        &surface.router,
        rpc(
            Some(&surface.alice),
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ),
    )
    .await;
    let mut hints: Vec<(String, Value, Value)> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap().to_owned(),
                tool["annotations"]["readOnlyHint"].clone(),
                tool["annotations"]["destructiveHint"].clone(),
            )
        })
        .collect();
    hints.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        hints,
        vec![
            ("execute_mutation".to_owned(), json!(false), json!(true)),
            ("execute_query".to_owned(), json!(true), Value::Null),
            ("introspect_schema".to_owned(), json!(true), Value::Null),
        ]
    );
}

#[tokio::test]
async fn the_schema_is_read_whole_by_type_or_by_field() {
    let surface = surface();
    let (overview, failed) = call(&surface, "introspect_schema", json!({})).await;
    assert!(!failed);
    assert!(overview.contains("type Query {\n"), "{overview}");
    assert!(overview.contains("type Mutation {\n"), "{overview}");
    assert!(overview.contains("\tviewer: Viewer!\n"), "{overview}");
    // A map, not the schema: the whole of it is far larger.
    assert!(overview.len() < 60_000, "{}", overview.len());

    let (viewer, failed) = call(
        &surface,
        "introspect_schema",
        json!({ "typeName": "Viewer" }),
    )
    .await;
    assert!(!failed);
    assert!(viewer.contains("\trole: ServerRoleType\n"), "{viewer}");

    let (field, failed) = call(
        &surface,
        "introspect_schema",
        json!({ "typeName": "Query.viewer" }),
    )
    .await;
    assert!(!failed);
    assert!(field.starts_with("type Query {\n"), "{field}");
    assert!(field.ends_with("\tviewer: Viewer!\n}"), "{field}");

    let (missing, failed) = call(
        &surface,
        "introspect_schema",
        json!({ "typeName": "viewer" }),
    )
    .await;
    assert!(failed);
    assert!(missing.contains("Close names: Viewer"), "{missing}");
}

#[tokio::test]
async fn a_query_runs_as_the_caller_with_its_variables() {
    let surface = surface();
    let (text, failed) = call(
        &surface,
        "execute_query",
        json!({
            "query": "query($first: Int) { viewer { user { username } } libraries(first: $first) { edges { node { id } } } }",
            "variables": { "first": 5 },
        }),
    )
    .await;
    assert!(!failed, "{text}");
    let result: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["data"]["viewer"]["user"]["username"], "alice");
    assert_eq!(result["data"]["libraries"]["edges"], json!([]));
}

#[tokio::test]
async fn each_execution_tool_takes_its_own_kind_of_operation() {
    let surface = surface();
    let (text, failed) = call(
        &surface,
        "execute_query",
        json!({ "query": "mutation { signOut }" }),
    )
    .await;
    assert!(failed);
    assert!(text.contains("read-only"), "{text}");

    let (text, failed) = call(
        &surface,
        "execute_mutation",
        json!({ "query": "{ viewer { role } }" }),
    )
    .await;
    assert!(failed);
    assert!(text.contains("runs mutations alone"), "{text}");

    let (text, failed) = call(
        &surface,
        "execute_mutation",
        json!({ "query": "mutation { signOut }" }),
    )
    .await;
    assert!(!failed, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({ "data": { "signOut": true } })
    );
}

#[tokio::test]
async fn a_document_the_schema_refuses_runs_nothing_and_says_why() {
    let (text, failed) = call(
        &surface(),
        "execute_query",
        json!({ "query": "{ viewer { rank } }" }),
    )
    .await;
    assert!(failed);
    assert!(
        text.starts_with("The schema refused the operation; nothing ran."),
        "{text}"
    );
    assert!(text.contains("(line 1, column 12)"), "{text}");
}

#[tokio::test]
async fn an_answer_too_long_is_refused_rather_than_cut() {
    let (text, failed) = call(
        &surface(),
        "execute_query",
        json!({ "query": "{ __schema { types { name description fields { name description args { name description } } } } }" }),
    )
    .await;
    assert!(failed);
    assert!(text.contains("over the 100000"), "{text}");
}

#[tokio::test]
async fn a_browser_page_is_refused() {
    let surface = surface();
    let mut request = rpc(
        Some(&surface.alice),
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    );
    request
        .headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    let (status, _, _) = send(&surface.router, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header(header::HOST, "media.example.org")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn discovery_names_this_server_at_the_address_used() {
    let surface = surface();
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let (status, _, metadata) = send(&surface.router, get(path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(metadata["resource"], "https://media.example.org/mcp");
        assert_eq!(
            metadata["authorization_servers"],
            json!(["https://media.example.org"])
        );
    }
    let (_, _, metadata) = send(
        &surface.router,
        get("/.well-known/oauth-authorization-server"),
    )
    .await;
    assert_eq!(metadata["issuer"], "https://media.example.org");
    assert_eq!(
        metadata["registration_endpoint"],
        "https://media.example.org/oauth/register"
    );
    assert_eq!(
        metadata["code_challenge_methods_supported"],
        json!(["S256"])
    );
    assert_eq!(
        metadata["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
}

fn post_json(path: &str, body: &Value) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn post_form(path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        form.append_pair(name, value);
    }
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.finish()))
        .unwrap()
}

#[tokio::test]
async fn a_client_registers_is_approved_and_trades_its_code_and_refresh_token() {
    let surface = surface();
    let (status, headers, registered) = send(
        &surface.router,
        post_json(
            "/oauth/register",
            &json!({
                "client_name": "Claude", "redirect_uris": [CALLBACK],
                "token_endpoint_auth_method": "client_secret_post",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    let client_id = registered["client_id"].as_str().unwrap().to_owned();

    // The browser is sent to the web client's approval page with the request as it came.
    let query = format!("response_type=code&client_id={client_id}&state=s");
    let (status, headers, _) =
        send(&surface.router, get(&format!("/oauth/authorize?{query}"))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("/web/oauth/authorize?{query}").as_str()
    );

    // The page approves through the official API, as alice.
    let approved = surface
        .schema
        .execute(
            async_graphql::Request::new(
                "mutation($input: AnswerMcpClientInput!) { approveMcpClient(input: $input) { redirectTo } }",
            )
            .variables(async_graphql::Variables::from_json(json!({ "input": {
                "clientId": client_id, "redirectUri": CALLBACK, "state": "s",
                "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256",
            }})))
            .data(Arc::clone(&surface.sessions))
            .data(surface.alice.clone()),
        )
        .await
        .data
        .into_json()
        .unwrap();
    let redirect = approved["approveMcpClient"]["redirectTo"].as_str().unwrap();
    let code = redirect
        .split_once("code=")
        .unwrap()
        .1
        .split('&')
        .next()
        .unwrap();

    let (status, headers, tokens) = send(
        &surface.router,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", CALLBACK),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["expires_in"], 3600);
    let refresh = tokens["refresh_token"].as_str().unwrap().to_owned();

    let (status, _, refused) = send(
        &surface.router,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", CALLBACK),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ],
        ),
    )
    .await;
    assert_eq!(
        (status, refused["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_grant"))
    );

    let (status, _, refreshed) = send(
        &surface.router,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", &client_id),
            ],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_ne!(refreshed["refresh_token"], refresh.as_str());
}

/// A form's fields, as a test writes them.
type Form<'a> = &'a [(&'a str, &'a str)];

#[tokio::test]
async fn the_token_endpoint_answers_in_rfc_6749_terms() {
    let surface = surface();
    let cases: [(Form, StatusCode, &str); 3] = [
        (
            &[("grant_type", "password")],
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
        ),
        (
            &[("grant_type", "refresh_token")],
            StatusCode::BAD_REQUEST,
            "invalid_request",
        ),
        (
            &[
                ("grant_type", "refresh_token"),
                ("client_id", "forged"),
                ("refresh_token", "x"),
            ],
            StatusCode::BAD_REQUEST,
            "invalid_grant",
        ),
    ];
    for (pairs, status, error) in cases {
        let (answered, _, body) = send(&surface.router, post_form("/oauth/token", pairs)).await;
        assert_eq!(
            (answered, body["error"].as_str()),
            (status, Some(error)),
            "{pairs:?}"
        );
    }
    let (status, _, body) = send(
        &surface.router,
        post_json(
            "/oauth/register",
            &json!({ "redirect_uris": ["http://claude.ai/cb"] }),
        ),
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_redirect_uri"))
    );
}
