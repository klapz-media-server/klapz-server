//! The three tools: reading the schema, running a query, running a mutation.
//!
//! An operation runs on the schema in process, as the token's user, exactly as `/graphql`
//! would run it for that user: no request leaves the process, and the schema's rights apply
//! unchanged. The tools add the checks an assistant needs to be told about clearly — which kind
//! of operation each takes, a document that does not parse, an answer too long to read. The
//! protocol around them is rmcp's.

use std::fmt::Write as _;
use std::sync::Arc;

use async_graphql::parser::parse_query;
use async_graphql::parser::types::{DocumentOperations, OperationType};
use async_graphql::{PathSegment, Request, Variables};
use axum::http::request::Parts;
use klapz_api::{ApiSchema, Sessions};
use klapz_core::Principal;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::catalog::SchemaCatalog;

pub const EXECUTE_QUERY: &str = "execute_query";
pub const EXECUTE_MUTATION: &str = "execute_mutation";

/// The longest answer a tool hands back, in bytes of JSON: past it an assistant's context
/// fills with one listing, so it is told to ask for less instead.
pub const MAX_RESULT_BYTES: usize = 100_000;

/// The longest document a tool takes.
const MAX_QUERY_BYTES: usize = 32 * 1024;

const INSTRUCTIONS: &str = "klapz is a media server; this is its official GraphQL API, run as \
    the user who signed in. Call `introspect_schema` without arguments first to see the root \
    fields, then with the names of the types an operation needs. Read with `execute_query`; \
    change the server with `execute_mutation`, which a person should confirm. Pass values as \
    `variables`, select only the fields needed and page lists with `first`. Ids are opaque \
    Relay global ids; lists are cursor connections.";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct IntrospectArguments {
    /// A type (`Movie`, `ItemFilterInput`), a directive as `@name`, or one field as
    /// `Type.field` (`Query.search`). Left out, the roots' fields in brief.
    type_name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ExecuteArguments {
    /// A GraphQL document holding the operation to run. Pass values through `variables`
    /// rather than writing them into the document.
    query: String,
    /// The values of the variables the document declares, by name.
    #[serde(default)]
    variables: Option<serde_json::Map<String, Value>>,
    /// Which operation to run, when the document holds several.
    operation_name: Option<String>,
}

/// The MCP server one request is answered by, over the schema.
#[derive(Clone)]
pub struct KlapzMcp {
    schema: ApiSchema,
    sessions: Arc<Sessions>,
    catalog: Arc<SchemaCatalog>,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for KlapzMcp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("KlapzMcp").finish_non_exhaustive()
    }
}

/// The caller the transport attached to the HTTP request carrying the call. None is an
/// internal error: the server's authentication lets no request without one reach `/mcp`.
fn caller(context: &RequestContext<RoleServer>) -> Result<Principal, ErrorData> {
    context
        .extensions
        .get::<Parts>()
        .and_then(|parts| parts.extensions.get::<Principal>())
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("the request carries no caller", None))
}

fn text(content: String) -> Vec<ContentBlock> {
    vec![ContentBlock::text(content)]
}

#[tool_router]
impl KlapzMcp {
    pub fn new(schema: ApiSchema, sessions: Arc<Sessions>, catalog: Arc<SchemaCatalog>) -> Self {
        Self {
            schema,
            sessions,
            catalog,
            tool_router: Self::tool_router(),
        }
    }

    /// Reads the schema of klapz's official GraphQL API, as SDL. Without `typeName`: the root
    /// types Query and Mutation, each field with the first line of its description. With
    /// `typeName`: that type's whole SDL (`Movie`, `ItemFilterInput`, `@specifiedBy`), or one
    /// field of it with every argument described (`Query.search`, `Mutation.markWatched`).
    /// Start here, then read the types the operation you write needs.
    #[tool(annotations(
        title = "Read the klapz GraphQL schema",
        read_only_hint = true,
        idempotent_hint = true,
        open_world_hint = false
    ))]
    async fn introspect_schema(
        &self,
        Parameters(arguments): Parameters<IntrospectArguments>,
    ) -> CallToolResult {
        match arguments
            .type_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            None => CallToolResult::success(text(self.catalog.overview().to_owned())),
            Some(name) => match self.catalog.lookup(name) {
                Ok(sdl) => CallToolResult::success(text(sdl)),
                Err(error) => CallToolResult::error(text(error.to_string())),
            },
        }
    }

    /// Runs a GraphQL query on klapz's official API, as the user who signed in, with that
    /// user's rights: what it may not see answers as if it did not exist. Read-only: a
    /// document holding a mutation is refused before anything runs. The document is checked
    /// against the schema first, and nothing runs when it does not hold. Answers the JSON
    /// result, `data` and any `errors`; one longer than 100000 bytes is refused, so select
    /// only the fields needed and page lists with `first`.
    #[tool(annotations(
        title = "Run a klapz GraphQL query",
        read_only_hint = true,
        idempotent_hint = true,
        open_world_hint = false
    ))]
    async fn execute_query(
        &self,
        Parameters(arguments): Parameters<ExecuteArguments>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .execute(caller(&context)?, OperationType::Query, arguments)
            .await)
    }

    /// Runs a GraphQL mutation on klapz's official API, as the user who signed in, with that
    /// user's rights. It changes the server — watch states, playlists, metadata, libraries,
    /// users — and some changes cannot be undone, deleting a library or a user among them.
    /// Only a mutation is taken; read with `execute_query`. The document is checked against
    /// the schema first, and nothing runs when it does not hold. A refusal the schema expects
    /// comes back in the payload's `userErrors`. Answers the JSON result; one longer than
    /// 100000 bytes is refused, the mutation having run.
    #[tool(annotations(
        title = "Run a klapz GraphQL mutation",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = false,
        open_world_hint = false
    ))]
    async fn execute_mutation(
        &self,
        Parameters(arguments): Parameters<ExecuteArguments>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .execute(caller(&context)?, OperationType::Mutation, arguments)
            .await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KlapzMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("klapz", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

impl KlapzMcp {
    async fn execute(
        &self,
        caller: Principal,
        expected: OperationType,
        arguments: ExecuteArguments,
    ) -> CallToolResult {
        if let Err(refusal) = check_operation(
            &arguments.query,
            arguments.operation_name.as_deref(),
            expected,
        ) {
            return CallToolResult::error(text(refusal));
        }
        let mut request = Request::new(arguments.query)
            .data(caller)
            .data(Arc::clone(&self.sessions));
        if let Some(variables) = arguments.variables {
            request = request.variables(Variables::from_json(Value::Object(variables)));
        }
        if let Some(name) = arguments.operation_name {
            request = request.operation_name(name);
        }
        let response = self.schema.execute(request).await;
        if response.data == async_graphql::Value::Null && !response.errors.is_empty() {
            return CallToolResult::error(text(describe_refusal(&response.errors)));
        }
        let answer = match serde_json::to_string(&response) {
            Ok(answer) => answer,
            Err(error) => {
                return CallToolResult::error(text(format!(
                    "the result could not be written: {error}"
                )))
            }
        };
        if answer.len() > MAX_RESULT_BYTES {
            return CallToolResult::error(text(format!(
                "The result is {} bytes, over the {MAX_RESULT_BYTES} this tool hands back{}. \
                 Select fewer fields, or page lists with a smaller `first`.",
                answer.len(),
                if expected == OperationType::Mutation {
                    "; the mutation ran"
                } else {
                    ""
                },
            )));
        }
        if response.errors.is_empty() {
            CallToolResult::success(text(answer))
        } else {
            CallToolResult::error(text(answer))
        }
    }
}

/// Refuses a document that does not parse, or whose operation is not of the kind the tool
/// runs. A query document holding a mutation is refused even when another of its operations
/// is the one named: read-only means the document, not only the operation chosen.
fn check_operation(
    query: &str,
    operation_name: Option<&str>,
    expected: OperationType,
) -> Result<(), String> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(format!(
            "The document is {} bytes, over the {MAX_QUERY_BYTES} this tool takes.",
            query.len()
        ));
    }
    let document = parse_query(query).map_err(|error| {
        let mut text = format!("The document does not parse: {error}");
        for position in error.positions() {
            let _ = write!(
                text,
                " (line {}, column {})",
                position.line, position.column
            );
        }
        text
    })?;
    let chosen = match (&document.operations, operation_name) {
        (DocumentOperations::Single(operation), _) => operation.node.ty,
        // Named operations, even one alone.
        (DocumentOperations::Multiple(operations), name) => {
            let mut candidates = operations
                .iter()
                .filter(|(candidate, _)| name.is_none_or(|name| candidate.as_str() == name));
            match (candidates.next(), candidates.next(), name) {
                (Some((_, operation)), None, _) => operation.node.ty,
                (None, _, Some(name)) => {
                    return Err(format!("The document holds no operation named `{name}`."))
                }
                _ => {
                    return Err(
                        "The document holds several operations: name the one to run \
                                with `operationName`."
                            .to_owned(),
                    )
                }
            }
        }
    };
    if expected == OperationType::Query
        && document
            .operations
            .iter()
            .any(|(_, operation)| operation.node.ty != OperationType::Query)
    {
        return Err(format!(
            "`{EXECUTE_QUERY}` is read-only and runs queries alone; run a mutation with \
             `{EXECUTE_MUTATION}`. Nothing ran."
        ));
    }
    if chosen != expected {
        return Err(match expected {
            OperationType::Mutation => format!(
                "`{EXECUTE_MUTATION}` runs mutations alone; read with `{EXECUTE_QUERY}`. \
                 Nothing ran."
            ),
            _ => format!("`{EXECUTE_QUERY}` runs queries alone. Nothing ran."),
        });
    }
    Ok(())
}

/// The errors of an operation the schema refused before running it, one per line.
fn describe_refusal(errors: &[async_graphql::ServerError]) -> String {
    let mut text = String::from("The schema refused the operation; nothing ran.");
    for error in errors {
        let _ = write!(text, "\n- {}", error.message);
        for location in &error.locations {
            let _ = write!(
                text,
                " (line {}, column {})",
                location.line, location.column
            );
        }
        if !error.path.is_empty() {
            let path: Vec<String> = error
                .path
                .iter()
                .map(|segment| match segment {
                    PathSegment::Field(name) => name.clone(),
                    PathSegment::Index(index) => index.to_string(),
                })
                .collect();
            let _ = write!(text, " at `{}`", path.join("."));
        }
    }
    text.push_str("\nRead the types concerned with `introspect_schema`.");
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_query_tool_refuses_any_mutation_in_its_document() {
        assert!(check_operation("{ viewer { role } }", None, OperationType::Query).is_ok());
        assert!(check_operation("query A { viewer { role } }", None, OperationType::Query).is_ok());
        assert!(check_operation("mutation { signOut }", None, OperationType::Query).is_err());
        let mixed = "query A { viewer { role } } mutation B { signOut }";
        assert!(check_operation(mixed, Some("A"), OperationType::Query).is_err());
        assert!(check_operation("subscription { x }", None, OperationType::Query).is_err());
    }

    #[test]
    fn a_mutation_tool_takes_the_mutation_named() {
        assert!(check_operation("mutation { signOut }", None, OperationType::Mutation).is_ok());
        let mixed = "query A { viewer { role } } mutation B { signOut }";
        assert!(check_operation(mixed, Some("B"), OperationType::Mutation).is_ok());
        assert!(check_operation(mixed, Some("A"), OperationType::Mutation).is_err());
        assert_eq!(
            check_operation(mixed, None, OperationType::Mutation),
            Err(
                "The document holds several operations: name the one to run with \
                 `operationName`."
                    .to_owned()
            )
        );
        assert_eq!(
            check_operation(mixed, Some("C"), OperationType::Mutation),
            Err("The document holds no operation named `C`.".to_owned())
        );
    }

    #[test]
    fn a_document_that_does_not_parse_says_where() {
        let refusal = check_operation("{ viewer { ", None, OperationType::Query).unwrap_err();
        assert!(
            refusal.starts_with("The document does not parse"),
            "{refusal}"
        );
        assert!(refusal.contains("line 1"), "{refusal}");
    }
}
