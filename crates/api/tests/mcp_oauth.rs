//! An MCP client signed in through OAuth on the official API: registration, approval once an
//! owner allowed it, the code exchanged with PKCE, refresh tokens rotated and a spent one
//! revoking its grant.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use klapz_api::{build_schema, ApiContext, ApiSchema};
use klapz_core::access::{AccessRepository, Extension, NewUser, ServerRole};
use klapz_core::testing::{InMemoryAccess, InMemoryLibrary, InMemoryMetadata};
use klapz_core::{Principal, UserId};
use serde_json::{json, Value};

/// RFC 7636, appendix B.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

struct Fixture {
    schema: ApiSchema,
    access: Arc<InMemoryAccess>,
    sessions: Arc<klapz_api::Sessions>,
    alice: UserId,
}

async fn fixture() -> Fixture {
    let access = Arc::new(InMemoryAccess::default());
    let alice = access
        .create_user(
            NewUser {
                username: "alice",
                email: None,
                role: ServerRole::User,
                active: true,
                password_hash: None,
            },
            0,
        )
        .await
        .unwrap()
        .id;
    // An owner switched alice's MCP extension on.
    access
        .connect_extension(alice, Extension::Mcp, "mcp", 0)
        .await
        .unwrap();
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
    Fixture {
        schema,
        access,
        sessions,
        alice,
    }
}

impl Fixture {
    async fn run(&self, query: &str, variables: Value, caller: Option<Principal>) -> Value {
        let mut request = async_graphql::Request::new(query)
            .variables(async_graphql::Variables::from_json(variables))
            .data(Arc::clone(&self.sessions));
        if let Some(caller) = caller {
            request = request.data(caller);
        }
        let response = self.schema.execute(request).await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        response.data.into_json().unwrap()
    }

    fn alice(&self) -> Principal {
        Principal {
            user: self.alice,
            name: "alice".to_owned(),
            role: ServerRole::User,
            libraries: klapz_core::access::LibraryAccess::Only(std::collections::HashMap::new()),
            server_identifier: None,
        }
    }

    async fn register(&self, redirect_uris: &[&str]) -> Value {
        self.run(
            "mutation($input: RegisterMcpClientInput!) {
                registerMcpClient(input: $input) {
                    clientId clientName redirectUris userErrors { field code }
                }
            }",
            json!({ "input": { "clientName": "Claude", "redirectUris": redirect_uris } }),
            None,
        )
        .await["registerMcpClient"]
            .clone()
    }

    async fn answer(&self, mutation: &str, input: Value) -> Value {
        self.run(
            &format!(
                "mutation($input: AnswerMcpClientInput!) {{
                    {mutation}(input: $input) {{ redirectTo userErrors {{ field code }} }}
                }}"
            ),
            json!({ "input": input }),
            Some(self.alice()),
        )
        .await[mutation]
            .clone()
    }

    async fn exchange(&self, input: Value) -> Value {
        self.run(
            "mutation($input: ExchangeMcpTokenInput!) {
                exchangeMcpToken(input: $input) { accessToken refreshToken expiresIn error }
            }",
            json!({ "input": input }),
            None,
        )
        .await["exchangeMcpToken"]
            .clone()
    }

    /// Registers, approves as alice, and redeems the code: the first tokens, and the client.
    async fn signed_in(&self) -> (Value, String) {
        let client_id = self.register(&[CALLBACK]).await["clientId"]
            .as_str()
            .unwrap()
            .to_owned();
        let approved = self
            .answer(
                "approveMcpClient",
                json!({
                    "clientId": client_id, "redirectUri": CALLBACK, "state": "s t",
                    "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256",
                }),
            )
            .await;
        let redirect = approved["redirectTo"].as_str().unwrap();
        let code = redirect
            .split_once("code=")
            .unwrap()
            .1
            .split('&')
            .next()
            .unwrap()
            .to_owned();
        let tokens = self
            .exchange(json!({
                "grantType": "AUTHORIZATION_CODE", "clientId": client_id, "code": code,
                "codeVerifier": VERIFIER, "redirectUri": CALLBACK,
            }))
            .await;
        (tokens, client_id)
    }

    async fn opens(&self, access_token: &str) -> Option<UserId> {
        klapz_core::oauth::grant_of_access(
            self.access.as_ref(),
            self.sessions.key(),
            access_token,
            klapz_core::now_epoch(),
        )
        .await
        .unwrap()
        .map(|grant| grant.user.id)
    }
}

#[tokio::test]
async fn a_client_registers_is_approved_and_redeems_its_code_once() {
    let fixture = fixture().await;
    let registered = fixture.register(&[CALLBACK]).await;
    assert_eq!(registered["clientName"], "Claude");
    let client_id = registered["clientId"].as_str().unwrap().to_owned();

    let shown = fixture
        .run(
            "query($id: String!, $uri: String!) { mcpClient(clientId: $id, redirectUri: $uri) { name redirectHost } }",
            json!({ "id": client_id, "uri": CALLBACK }),
            None,
        )
        .await;
    assert_eq!(
        shown["mcpClient"],
        json!({ "name": "Claude", "redirectHost": "claude.ai" })
    );

    let approved = fixture
        .answer(
            "approveMcpClient",
            json!({
                "clientId": client_id, "redirectUri": CALLBACK, "state": "s t",
                "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256",
            }),
        )
        .await;
    let redirect = approved["redirectTo"].as_str().unwrap();
    assert!(
        redirect.starts_with(&format!("{CALLBACK}?code=")),
        "{redirect}"
    );
    assert!(redirect.ends_with("&state=s+t"), "{redirect}");

    let code = redirect
        .split_once("code=")
        .unwrap()
        .1
        .split('&')
        .next()
        .unwrap();
    let wrong_verifier = fixture
        .exchange(json!({
            "grantType": "AUTHORIZATION_CODE", "clientId": client_id, "code": code,
            "codeVerifier": VERIFIER.replace('d', "e"), "redirectUri": CALLBACK,
        }))
        .await;
    assert_eq!(wrong_verifier["error"], "INVALID_GRANT");
    // The failed attempt used the code up.
    let again = fixture
        .exchange(json!({
            "grantType": "AUTHORIZATION_CODE", "clientId": client_id, "code": code,
            "codeVerifier": VERIFIER, "redirectUri": CALLBACK,
        }))
        .await;
    assert_eq!(again["error"], "INVALID_GRANT");

    let (tokens, _) = fixture.signed_in().await;
    assert_eq!(tokens["error"], Value::Null);
    assert_eq!(tokens["expiresIn"], 3600);
    assert_eq!(
        fixture.opens(tokens["accessToken"].as_str().unwrap()).await,
        Some(fixture.alice)
    );
    let devices = fixture
        .access
        .devices(fixture.alice, Extension::Mcp)
        .await
        .unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        (
            devices[0].device.name.as_str(),
            devices[0].device.client.as_str()
        ),
        ("Claude", "claude.ai")
    );
}

#[tokio::test]
async fn a_refresh_token_is_replaced_and_presented_again_revokes_its_grant() {
    let fixture = fixture().await;
    let (first, client_id) = fixture.signed_in().await;
    let refresh = |token: &Value| json!({ "grantType": "REFRESH_TOKEN", "clientId": client_id, "refreshToken": token });
    let second = fixture.exchange(refresh(&first["refreshToken"])).await;
    assert_eq!(second["error"], Value::Null);
    assert_ne!(second["refreshToken"], first["refreshToken"]);
    assert_eq!(
        fixture.opens(second["accessToken"].as_str().unwrap()).await,
        Some(fixture.alice)
    );

    // Another client cannot spend it.
    let other = fixture.register(&[CALLBACK]).await["clientId"].clone();
    let stolen = fixture
        .exchange(json!({
            "grantType": "REFRESH_TOKEN", "clientId": other, "refreshToken": second["refreshToken"],
        }))
        .await;
    assert_eq!(stolen["error"], "INVALID_GRANT");

    let replayed = fixture.exchange(refresh(&first["refreshToken"])).await;
    assert_eq!(replayed["error"], "INVALID_GRANT");
    // The grant is gone, with every token it gave.
    assert_eq!(
        fixture.opens(second["accessToken"].as_str().unwrap()).await,
        None
    );
    let after = fixture.exchange(refresh(&second["refreshToken"])).await;
    assert_eq!(after["error"], "INVALID_GRANT");
}

#[tokio::test]
async fn nothing_goes_to_an_address_the_client_did_not_register() {
    let fixture = fixture().await;
    let client_id = fixture.register(&[CALLBACK]).await["clientId"].clone();
    for mutation in ["approveMcpClient", "declineMcpClient"] {
        let answered = fixture
            .answer(
                mutation,
                json!({
                    "clientId": client_id, "redirectUri": "https://evil.example/cb",
                    "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256",
                }),
            )
            .await;
        assert_eq!(
            answered,
            json!({
                "redirectTo": null,
                "userErrors": [{ "field": ["input", "clientId"], "code": "INVALID_CLIENT" }],
            })
        );
    }
    let forged = fixture
        .answer(
            "approveMcpClient",
            json!({ "clientId": "forged", "redirectUri": CALLBACK, "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256" }),
        )
        .await;
    assert_eq!(forged["redirectTo"], Value::Null);

    // A registered address hears of every other refusal.
    let plain = fixture
        .answer(
            "approveMcpClient",
            json!({ "clientId": client_id, "redirectUri": CALLBACK, "codeChallengeMethod": "plain", "codeChallenge": CHALLENGE, "state": "x" }),
        )
        .await;
    assert_eq!(
        plain["redirectTo"],
        format!(
            "{CALLBACK}?error=invalid_request&error_description=PKCE+with+S256+is+required&state=x"
        )
    );
    let declined = fixture
        .answer(
            "declineMcpClient",
            json!({ "clientId": client_id, "redirectUri": CALLBACK, "state": "x" }),
        )
        .await;
    assert_eq!(
        declined["redirectTo"],
        format!("{CALLBACK}?error=access_denied&state=x")
    );
}

#[tokio::test]
async fn a_registration_names_safe_addresses_only() {
    let fixture = fixture().await;
    let refused = fixture.register(&["http://claude.ai/callback"]).await;
    assert_eq!(refused["clientId"], Value::Null);
    assert_eq!(
        refused["userErrors"],
        json!([{ "field": ["input", "redirectUris"], "code": "INVALID_REDIRECT_URI" }])
    );
    assert_eq!(
        fixture.register(&[]).await["userErrors"][0]["code"],
        "REDIRECT_URI_COUNT"
    );
}

#[tokio::test]
async fn a_user_whose_mcp_an_owner_has_not_switched_on_approves_nothing() {
    let fixture = fixture().await;
    fixture
        .access
        .disable_extension(fixture.alice, Extension::Mcp, 0)
        .await
        .unwrap();
    let client_id = fixture.register(&[CALLBACK]).await["clientId"].clone();
    let refused = fixture
        .answer(
            "approveMcpClient",
            json!({
                "clientId": client_id, "redirectUri": CALLBACK, "state": "x",
                "codeChallenge": CHALLENGE, "codeChallengeMethod": "S256",
            }),
        )
        .await;
    assert_eq!(
        refused,
        json!({
            "redirectTo": format!(
                "{CALLBACK}?error=access_denied&error_description=an+owner+has+not+switched+this+user%27s+MCP+extension+on&state=x"
            ),
            "userErrors": [{ "field": [], "code": "EXTENSION_DISABLED" }],
        })
    );
    // Approving did not switch it on.
    assert!(!fixture
        .access
        .extensions(fixture.alice)
        .await
        .unwrap()
        .iter()
        .any(|connection| connection.extension == Extension::Mcp && connection.enabled));
}
