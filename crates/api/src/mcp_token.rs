//! A user creating a personal token for one of its MCP clients, on the official API. The rules
//! are `core::mcp_token`'s; listing and revoking go through the extension's devices.

use async_graphql::{Context, Enum, InputObject, Result, SimpleObject};
use klapz_core::mcp_token::{TokenError, NAME_LENGTH};
use klapz_core::now_epoch;

use crate::access::{require_caller, ExtensionDeviceObject};
use crate::schema::ApiContext;

/// Why a personal token was not created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum CreateMcpTokenErrorCode {
    /// An owner has not switched the caller's MCP extension on.
    ExtensionDisabled,
    /// The name is empty or longer than 64 characters.
    InvalidName,
}

/// A problem with what was asked.
#[derive(Debug, Clone, SimpleObject)]
pub struct CreateMcpTokenError {
    /// The input field at fault, as a path from the input's root. Empty when the fault is
    /// not one field's.
    pub field: Vec<String>,
    /// What went wrong, for a person.
    pub message: String,
    /// What went wrong, for a program.
    pub code: CreateMcpTokenErrorCode,
}

/// A token to create for one of the caller's MCP clients.
#[derive(Debug, InputObject)]
pub struct CreateMcpTokenInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// The client the token is for, as the caller will recognize it in its list: `Claude Code
    /// on my laptop`. 1 to 64 characters.
    pub name: String,
}

/// What `createMcpToken` did.
#[derive(Debug, SimpleObject)]
pub struct CreateMcpTokenPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// The token, which `/mcp` takes as `Authorization: Bearer`. Shown this once: the server
    /// keeps only its digest. Null when it was not created.
    #[graphql(secret)]
    pub token: Option<String>,
    /// The token as a device of the caller's MCP extension, which `forgetExtensionDevice`
    /// revokes. Null when it was not created.
    pub device: Option<ExtensionDeviceObject>,
    /// Why it was not created. Empty when it was.
    pub user_errors: Vec<CreateMcpTokenError>,
}

pub(crate) async fn create_mcp_token(
    context: &Context<'_>,
    input: CreateMcpTokenInput,
) -> Result<CreateMcpTokenPayload> {
    let caller = require_caller(context)?;
    let api = context.data::<ApiContext>()?;
    let refused = |field: &[&str], code, message: String| CreateMcpTokenPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        token: None,
        device: None,
        user_errors: vec![CreateMcpTokenError {
            field: field.iter().map(|&name| name.to_owned()).collect(),
            message,
            code,
        }],
    };
    match klapz_core::mcp_token::create(api.access.as_ref(), caller.user, &input.name, now_epoch())
        .await
    {
        Ok((token, device)) => Ok(CreateMcpTokenPayload {
            client_mutation_id: input.client_mutation_id,
            token: Some(token),
            device: Some(ExtensionDeviceObject(device)),
            user_errors: Vec::new(),
        }),
        Err(error @ TokenError::NotConnected) => Ok(refused(
            &[],
            CreateMcpTokenErrorCode::ExtensionDisabled,
            error.to_string(),
        )),
        Err(TokenError::InvalidName) => Ok(refused(
            &["input", "name"],
            CreateMcpTokenErrorCode::InvalidName,
            format!("a token is named by 1 to {NAME_LENGTH} characters"),
        )),
        Err(TokenError::Access(error)) => Err(error.into()),
    }
}
