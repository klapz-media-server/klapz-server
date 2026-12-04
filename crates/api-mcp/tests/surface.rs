//! The MCP surface driven as a client drives it: JSON-RPC over `POST /mcp` with the caller
//! attached as the server's authentication attaches it, and the OAuth endpoints a client signs
//! its user in through. Every query and mutation of the schema runs through it as through
//! `/graphql`, with the caller's rights.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use klapz_api::{build_schema, ApiContext, ApiSchema};
use klapz_core::access::{AccessRepository, Extension, ServerRole};
use klapz_core::library::{LibrarySection, SectionKind};
use klapz_core::testing::{InMemoryAccess, InMemoryLibrary, InMemoryMetadata};
use klapz_core::{Principal, SectionId};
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
    access: Arc<InMemoryAccess>,
    /// A user given no library, whose MCP extension an owner switched on.
    alice: Principal,
    owner: Principal,
}

/// One library, `Films`, that only the owner reaches.
async fn surface() -> Surface {
    let access = Arc::new(InMemoryAccess::default());
    let alice = access.add_user("alice", ServerRole::User).unwrap();
    access
        .connect_extension(alice.id, Extension::Mcp, "mcp", 0)
        .await
        .unwrap();
    let films = LibrarySection {
        id: SectionId::new(4),
        kind: SectionKind::Movie,
        title: "Films".to_owned(),
        title_sort: None,
        language: klapz_core::language::LanguageTag::parse("en-US").unwrap(),
        uuid: "2cd48489-54c0-41e9-ae62-f3dcb0f3c249".to_owned(),
        created_at: 0,
        updated_at: 0,
        scanned_at: None,
        content_changed_at: 0,
        hidden: false,
    };
    let schema = build_schema(ApiContext {
        capabilities: klapz_core::ServerCapabilities::new(
            klapz_core::ServerIdentity::new("0000000000000000000000000000000000000000", "0.1.0"),
            0,
        ),
        library: Arc::new(InMemoryLibrary::new(vec![films])),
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
        access,
        alice: Principal {
            user: alice.id,
            name: "alice".to_owned(),
            role: ServerRole::User,
            libraries: klapz_core::access::LibraryAccess::Only(std::collections::HashMap::new()),
            server_identifier: None,
        },
        owner: klapz_core::testing::owner(),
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
    call_as(surface, &surface.alice, name, arguments).await
}

async fn call_as(
    surface: &Surface,
    caller: &Principal,
    name: &str,
    arguments: Value,
) -> (String, bool) {
    let (status, _, reply) = send(
        &surface.router,
        rpc(
            Some(caller),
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
    let surface = surface().await;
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
    let surface = surface().await;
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
    let surface = surface().await;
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
    let surface = surface().await;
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
        json!({ "mutation": "{ viewer { role } }" }),
    )
    .await;
    assert!(failed);
    assert!(text.contains("mutations alone"), "{text}");

    let (text, failed) = call(
        &surface,
        "execute_mutation",
        json!({ "mutation": "mutation { signOut }" }),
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
        &surface().await,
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
        &surface().await,
        "execute_query",
        json!({ "query": "{ __schema { types { name description fields { name description args { name description } } } } }" }),
    )
    .await;
    assert!(failed);
    assert!(text.contains("over the 100000"), "{text}");
}

#[tokio::test]
async fn a_browser_page_is_refused() {
    let surface = surface().await;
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
    let surface = surface().await;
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
    let surface = surface().await;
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
    let surface = surface().await;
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

const CREATE_TOKEN: &str = r#"createMcpToken(input: { name: "smuggled" }) { token }"#;

/// How many devices alice's MCP extension holds: what creating a token adds to.
async fn alice_devices(surface: &Surface) -> usize {
    surface
        .access
        .devices(surface.alice.user, Extension::Mcp)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_document_mixing_kinds_runs_nothing_through_either_tool() {
    let surface = surface().await;
    let mixed = format!("query A {{ viewer {{ role }} }} mutation B {{ {CREATE_TOKEN} }}");
    for (tool, argument, name) in [
        ("execute_query", "query", "A"),
        ("execute_query", "query", "B"),
        ("execute_mutation", "mutation", "B"),
        ("execute_mutation", "mutation", "A"),
    ] {
        let (text, failed) = call(
            &surface,
            tool,
            json!({ argument: mixed, "operationName": name }),
        )
        .await;
        assert!(failed, "{tool} {name}: {text}");
        assert!(text.ends_with("Nothing ran."), "{tool} {name}: {text}");
    }
    let subscription = format!("subscription S {{ x }} mutation B {{ {CREATE_TOKEN} }}");
    let (text, failed) = call(
        &surface,
        "execute_mutation",
        json!({ "mutation": subscription, "operationName": "B" }),
    )
    .await;
    assert!(failed);
    assert!(text.starts_with("Subscriptions"), "{text}");
    assert_eq!(alice_devices(&surface).await, 0);

    // The same mutation alone goes through the mutation tool.
    let (text, failed) = call(
        &surface,
        "execute_mutation",
        json!({ "mutation": format!("mutation {{ {CREATE_TOKEN} }}") }),
    )
    .await;
    assert!(!failed, "{text}");
    assert_eq!(alice_devices(&surface).await, 1);
}

#[tokio::test]
async fn a_tool_argument_of_the_other_tool_is_refused() {
    let surface = surface().await;
    let (_, _, reply) = send(
        &surface.router,
        rpc(
            Some(&surface.alice),
            &json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "execute_query",
                    "arguments": { "mutation": format!("mutation {{ {CREATE_TOKEN} }}") },
                },
            }),
        ),
    )
    .await;
    assert!(
        reply["error"].is_object() || reply["result"]["isError"] == json!(true),
        "{reply}"
    );
    assert_eq!(alice_devices(&surface).await, 0);
}

/// Runs an operation on `/graphql`'s schema as `caller`, as the endpoint does.
async fn on_graphql(surface: &Surface, caller: &Principal, document: &str) -> Value {
    let request = async_graphql::Request::new(document)
        .data(Arc::clone(&surface.sessions))
        .data(caller.clone());
    serde_json::to_value(surface.schema.execute(request).await).unwrap()
}

#[tokio::test]
async fn a_user_reads_and_changes_through_mcp_what_it_may_on_graphql_and_nothing_more() {
    let surface = surface().await;
    let libraries = "{ libraries(first: 10) { edges { node { title } } } }";
    let (text, failed) = call_as(
        &surface,
        &surface.owner,
        "execute_query",
        json!({ "query": libraries }),
    )
    .await;
    assert!(!failed, "{text}");
    let seen: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        seen["data"]["libraries"]["edges"][0]["node"]["title"],
        "Films"
    );
    assert_eq!(seen, on_graphql(&surface, &surface.owner, libraries).await);

    // Alice was given no library: it does not exist for her, on either surface.
    let (text, failed) = call(&surface, "execute_query", json!({ "query": libraries })).await;
    assert!(!failed, "{text}");
    let seen: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(seen["data"]["libraries"]["edges"], json!([]));
    assert_eq!(seen, on_graphql(&surface, &surface.alice, libraries).await);

    // Nor may she do what only an owner may: the same refusal, as GraphQL gives it.
    let promote = format!(
        r#"mutation {{ setUserRole(input: {{ userId: "{}", role: OWNER }}) {{ user {{ role }} userErrors {{ code }} }} }}"#,
        klapz_api::node::GlobalId::encode("User", surface.alice.user.get())
    );
    let (text, failed) = call(&surface, "execute_mutation", json!({ "mutation": promote })).await;
    let refused: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        refused,
        on_graphql(&surface, &surface.alice, &promote).await
    );
    assert!(
        failed || refused["data"]["setUserRole"]["user"].is_null(),
        "{refused}"
    );
}

const ROOT_FIELDS: &str = "{ __schema {
    queryType { name } mutationType { name }
    types {
        kind name
        fields { name args { name defaultValue type { ...Reference } } type { ...Reference } }
        inputFields { name defaultValue type { ...Reference } }
        enumValues { name }
    }
} }
fragment Reference on __Type {
    kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name } } } }
}";

/// The schema's types by name, as introspection describes them.
struct Types(std::collections::HashMap<String, Value>);

impl Types {
    fn named(reference: &Value) -> &Value {
        match reference["kind"].as_str() {
            Some("NON_NULL" | "LIST") => Self::named(&reference["ofType"]),
            _ => reference,
        }
    }

    /// Whether an argument or input field must be given: non-null, without a default.
    fn required(value: &Value) -> bool {
        value["type"]["kind"] == "NON_NULL" && value["defaultValue"].is_null()
    }

    /// A literal the schema accepts for this type: what an assistant could have written.
    fn literal(&self, reference: &Value) -> String {
        match reference["kind"].as_str().unwrap() {
            "NON_NULL" => self.literal(&reference["ofType"]),
            "LIST" => format!("[{}]", self.literal(&reference["ofType"])),
            "ENUM" => self.0[reference["name"].as_str().unwrap()]["enumValues"][0]["name"]
                .as_str()
                .unwrap()
                .to_owned(),
            "INPUT_OBJECT" => {
                let fields: Vec<String> = self.0[reference["name"].as_str().unwrap()]
                    ["inputFields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|field| Self::required(field))
                    .map(|field| {
                        format!(
                            "{}: {}",
                            field["name"].as_str().unwrap(),
                            self.literal(&field["type"])
                        )
                    })
                    .collect();
                format!("{{ {} }}", fields.join(", "))
            }
            _ => match reference["name"].as_str().unwrap() {
                "Int" => "1".to_owned(),
                "Float" => "1.5".to_owned(),
                "Boolean" => "false".to_owned(),
                "DateTime" => "\"2020-01-01T00:00:00Z\"".to_owned(),
                "Int64" => "\"1\"".to_owned(),
                _ => "\"x\"".to_owned(),
            },
        }
    }

    /// A document running one root field, its required arguments given.
    fn document(&self, keyword: &str, field: &Value) -> String {
        let arguments: Vec<String> = field["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|argument| Self::required(argument))
            .map(|argument| {
                format!(
                    "{}: {}",
                    argument["name"].as_str().unwrap(),
                    self.literal(&argument["type"])
                )
            })
            .collect();
        let arguments = if arguments.is_empty() {
            String::new()
        } else {
            format!("({})", arguments.join(", "))
        };
        let selection = match Self::named(&field["type"])["kind"].as_str() {
            Some("OBJECT" | "INTERFACE" | "UNION") => " { __typename }",
            _ => "",
        };
        format!(
            "{keyword} {{ {}{arguments}{selection} }}",
            field["name"].as_str().unwrap()
        )
    }
}

/// Every query and mutation of the schema, run by the owner through `/graphql` on one server
/// and through MCP on another just like it, in the same order: the answers are the same. A new
/// root field is covered the day it is added.
#[tokio::test]
async fn every_query_and_mutation_runs_through_mcp_as_on_graphql() {
    let graphql = surface().await;
    let mcp = surface().await;
    let introspection = on_graphql(&graphql, &graphql.owner, ROOT_FIELDS).await;
    let schema = &introspection["data"]["__schema"];
    let types = Types(
        schema["types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kind| (kind["name"].as_str().unwrap().to_owned(), kind.clone()))
            .collect(),
    );
    let mut ran = 0;
    let mut mismatches = Vec::new();
    for (keyword, tool, argument, root) in [
        (
            "query",
            "execute_query",
            "query",
            &schema["queryType"]["name"],
        ),
        (
            "mutation",
            "execute_mutation",
            "mutation",
            &schema["mutationType"]["name"],
        ),
    ] {
        for field in types.0[root.as_str().unwrap()]["fields"]
            .as_array()
            .unwrap()
        {
            let document = types.document(keyword, field);
            let expected = on_graphql(&graphql, &graphql.owner, &document).await;
            let (text, _) = call_as(
                &mcp,
                &mcp.owner,
                tool,
                json!({ argument: document.clone() }),
            )
            .await;
            ran += 1;
            let refused_before_running = expected["data"].is_null()
                && expected["errors"]
                    .as_array()
                    .is_some_and(|errors| errors.iter().all(|error| error["path"].is_null()));
            assert!(
                !refused_before_running,
                "the test wrote a document the schema refuses: {document}\n{expected}"
            );
            match serde_json::from_str::<Value>(&text) {
                Ok(answer) if answer == expected => {}
                _ => mismatches.push(format!("{document}\n  graphql: {expected}\n  mcp: {text}")),
            }
        }
    }
    assert!(ran > 100, "{ran} root fields");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
