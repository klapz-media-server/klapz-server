//! MCP personal tokens on the official API: an owner switches a user's MCP extension on, the
//! user creates a token per client, shown once, listed as a device with its last use, and
//! revoked by the user or an owner; switching the extension off or shutting the user out ends
//! them all.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use klapz_api::{build_schema, ApiContext, ApiSchema, GlobalId};
use klapz_core::access::{AccessRepository, Extension, NewUser, ServerRole};
use klapz_core::testing::{InMemoryAccess, InMemoryLibrary, InMemoryMetadata};
use klapz_core::{Principal, UserId};
use serde_json::{json, Value};

struct Fixture {
    schema: ApiSchema,
    access: Arc<InMemoryAccess>,
    sessions: Arc<klapz_api::Sessions>,
    alice: UserId,
}

/// `alice`, an active user whose MCP extension no owner has switched on yet.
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

const CONNECT: &str = "mutation($user: ID!) {
    connectExtension(userId: $user, extension: MCP) { userExtension { extension enabled } }
}";
const DISABLE: &str = "mutation($user: ID!) { disableExtension(userId: $user, extension: MCP) }";
const CREATE: &str = "mutation($name: String!) {
    createMcpToken(input: { name: $name }) {
        token
        device { deviceId deviceName client createdAt lastUsedAt }
        userErrors { field code }
    }
}";
const DEVICES: &str = "query($user: ID!) { node(id: $user) { ... on User {
    extensions { nodes { extension devices { deviceId deviceName client lastUsedAt } } }
} } }";
const FORGET: &str = "mutation($user: ID!, $device: String!) {
    forgetExtensionDevice(userId: $user, extension: MCP, deviceId: $device)
}";

fn bob() -> Principal {
    Principal {
        user: UserId::new(77),
        name: "bob".to_owned(),
        role: ServerRole::User,
        libraries: klapz_core::access::LibraryAccess::Only(std::collections::HashMap::new()),
        server_identifier: None,
    }
}

impl Fixture {
    async fn execute(
        &self,
        caller: Principal,
        query: &str,
        variables: Value,
    ) -> async_graphql::Response {
        self.schema
            .execute(
                async_graphql::Request::new(query)
                    .data(caller)
                    .data(Arc::clone(&self.sessions))
                    .variables(async_graphql::Variables::from_json(variables)),
            )
            .await
    }

    async fn run(&self, caller: Principal, query: &str, variables: Value) -> Value {
        let response = self.execute(caller, query, variables).await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        response.data.into_json().unwrap()
    }

    fn as_alice(&self) -> Principal {
        Principal {
            user: self.alice,
            name: "alice".to_owned(),
            role: ServerRole::User,
            libraries: klapz_core::access::LibraryAccess::Only(std::collections::HashMap::new()),
            server_identifier: None,
        }
    }

    fn alice_id(&self) -> Value {
        json!({ "user": GlobalId::encode("User", self.alice.get()) })
    }

    async fn allow(&self) {
        self.run(klapz_core::testing::owner(), CONNECT, self.alice_id())
            .await;
    }

    async fn create(&self, name: &str) -> Value {
        self.run(self.as_alice(), CREATE, json!({ "name": name }))
            .await["createMcpToken"]
            .clone()
    }

    /// The user a token opens `/mcp` as, recording its use.
    async fn opens(&self, token: &str) -> Option<UserId> {
        klapz_core::mcp_token::grant_of_token(self.access.as_ref(), token, klapz_core::now_epoch())
            .await
            .unwrap()
            .map(|grant| grant.user.id)
    }

    async fn devices(&self) -> Value {
        let listed = self.run(self.as_alice(), DEVICES, self.alice_id()).await;
        listed["node"]["extensions"]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|connection| connection["extension"] == "MCP")
            .map_or(json!([]), |connection| connection["devices"].clone())
    }
}

#[tokio::test]
async fn only_an_owner_switches_a_user_s_mcp_on_and_off() {
    let fixture = fixture().await;
    for (caller, mutation) in [
        (fixture.as_alice(), CONNECT),
        (bob(), CONNECT),
        (fixture.as_alice(), DISABLE),
    ] {
        let refused = fixture.execute(caller, mutation, fixture.alice_id()).await;
        assert!(!refused.errors.is_empty(), "{mutation}");
    }
    let on = fixture
        .run(klapz_core::testing::owner(), CONNECT, fixture.alice_id())
        .await;
    assert_eq!(
        on["connectExtension"]["userExtension"],
        json!({ "extension": "MCP", "enabled": true })
    );
    let off = fixture
        .run(klapz_core::testing::owner(), DISABLE, fixture.alice_id())
        .await;
    assert_eq!(off["disableExtension"], json!(true));
}

#[tokio::test]
async fn a_token_waits_for_an_owner_to_allow_the_extension() {
    let fixture = fixture().await;
    assert_eq!(
        fixture.create("Claude Code").await,
        json!({
            "token": null,
            "device": null,
            "userErrors": [{ "field": [], "code": "EXTENSION_DISABLED" }],
        })
    );
    fixture.allow().await;
    assert_eq!(fixture.create("Claude Code").await["userErrors"], json!([]));
}

#[tokio::test]
async fn a_token_is_shown_once_listed_with_its_last_use_and_revoked_by_its_user() {
    let fixture = fixture().await;
    fixture.allow().await;
    let created = fixture.create("  Claude Code on my laptop ").await;
    let token = created["token"].as_str().unwrap().to_owned();
    let hex = token.strip_prefix("klapz_mcp_").unwrap();
    assert!(
        hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{token}"
    );
    let device = &created["device"];
    assert_eq!(device["deviceName"], "Claude Code on my laptop");
    assert_eq!(device["client"], "");
    assert_eq!(device["lastUsedAt"], Value::Null);
    assert!(device["createdAt"].is_string());

    // Stored as a digest: the list names the device, never the token.
    let listed = fixture.devices().await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(!listed.to_string().contains(hex));
    assert_eq!(listed[0]["lastUsedAt"], Value::Null);

    assert_eq!(fixture.opens(&token).await, Some(fixture.alice));
    assert!(fixture.devices().await[0]["lastUsedAt"].is_string());
    // A token is not its digest, nor anything without the prefix.
    assert_eq!(fixture.opens(hex).await, None);
    assert_eq!(
        fixture
            .opens(&klapz_core::access::token_digest(&token))
            .await,
        None
    );

    let target = json!({
        "user": GlobalId::encode("User", fixture.alice.get()),
        "device": device["deviceId"],
    });
    assert!(!fixture
        .execute(bob(), FORGET, target.clone())
        .await
        .errors
        .is_empty());
    assert_eq!(fixture.opens(&token).await, Some(fixture.alice));
    let forgotten = fixture.run(fixture.as_alice(), FORGET, target).await;
    assert_eq!(forgotten["forgetExtensionDevice"], json!(true));
    assert_eq!(fixture.opens(&token).await, None);
    assert_eq!(fixture.devices().await, json!([]));
}

#[tokio::test]
async fn an_owner_revokes_one_token_or_all_of_them() {
    let fixture = fixture().await;
    fixture.allow().await;
    let laptop = fixture.create("laptop").await;
    let desktop = fixture.create("desktop").await;
    let token_of = |created: &Value| created["token"].as_str().unwrap().to_owned();

    let target = json!({
        "user": GlobalId::encode("User", fixture.alice.get()),
        "device": laptop["device"]["deviceId"],
    });
    fixture
        .run(klapz_core::testing::owner(), FORGET, target)
        .await;
    assert_eq!(fixture.opens(&token_of(&laptop)).await, None);
    assert_eq!(
        fixture.opens(&token_of(&desktop)).await,
        Some(fixture.alice)
    );

    fixture
        .run(klapz_core::testing::owner(), DISABLE, fixture.alice_id())
        .await;
    assert_eq!(fixture.opens(&token_of(&desktop)).await, None);
    // Switched back on, the extension has forgotten its tokens.
    fixture.allow().await;
    assert_eq!(fixture.opens(&token_of(&desktop)).await, None);
    assert_eq!(fixture.devices().await, json!([]));
}

#[tokio::test]
async fn an_inactive_user_s_tokens_open_nothing() {
    let fixture = fixture().await;
    fixture.allow().await;
    let token = fixture.create("laptop").await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture
        .access
        .set_active(fixture.alice, false, 0)
        .await
        .unwrap();
    assert_eq!(fixture.opens(&token).await, None);
    fixture
        .access
        .set_active(fixture.alice, true, 0)
        .await
        .unwrap();
    assert_eq!(fixture.opens(&token).await, Some(fixture.alice));
    fixture.access.delete_user(fixture.alice).await.unwrap();
    assert_eq!(fixture.opens(&token).await, None);
}

#[tokio::test]
async fn a_token_is_named_by_1_to_64_characters() {
    let fixture = fixture().await;
    fixture.allow().await;
    for name in ["", "   ", &"x".repeat(65)] {
        assert_eq!(
            fixture.create(name).await["userErrors"],
            json!([{ "field": ["input", "name"], "code": "INVALID_NAME" }]),
            "{name:?}"
        );
    }
    assert_eq!(fixture.devices().await, json!([]));
}

#[tokio::test]
async fn nobody_creates_a_token() {
    let fixture = fixture().await;
    let response = fixture
        .schema
        .execute(
            async_graphql::Request::new(CREATE)
                .data(Arc::clone(&fixture.sessions))
                .variables(async_graphql::Variables::from_json(json!({ "name": "x" }))),
        )
        .await;
    assert!(!response.errors.is_empty());
    assert!(fixture
        .access
        .devices(fixture.alice, Extension::Mcp)
        .await
        .unwrap()
        .is_empty());
}
