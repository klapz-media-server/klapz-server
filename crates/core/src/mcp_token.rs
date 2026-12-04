//! Personal tokens: what a user creates in its settings for an MCP client that sends a header
//! rather than signing in through OAuth.
//!
//! Each token is a device of the user's MCP connection, beside its OAuth grants, named after
//! the client the user meant it for; only its digest is stored, so it is shown once, when it is
//! created. It opens `/mcp` with the user's own rights while the connection an owner switched
//! on stays on and the user active, and nothing else. Revoking it is forgetting its device.

use crate::access::{
    new_device_id, new_token, open_device, token_digest, AccessError, AccessRepository, Extension,
    ExtensionDevice, Grant, SignedInDevice,
};
use crate::ids::UserId;

/// What every personal token starts with, so that a secret scanner recognizes one that leaked
/// and the transport tells it from an OAuth access token without a lookup.
pub const PREFIX: &str = "klapz_mcp_";

/// The longest name a token may be given, in characters.
pub const NAME_LENGTH: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    /// The user's MCP connection is missing or switched off: an owner has not allowed it.
    #[error("an owner has not switched this user's MCP extension on")]
    NotConnected,
    #[error("a token is named by 1 to {NAME_LENGTH} characters")]
    InvalidName,
    #[error(transparent)]
    Access(AccessError),
}

/// A name trimmed, without control characters, of 1 to [`NAME_LENGTH`] characters.
fn checked_name(name: &str) -> Option<String> {
    let name: String = name
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    let length = name.chars().count();
    (1..=NAME_LENGTH).contains(&length).then_some(name)
}

/// Creates a token for one of `user`'s clients: the token, to show once, and the device it
/// is.
///
/// # Errors
///
/// [`TokenError::NotConnected`] when the user's MCP connection is not on,
/// [`TokenError::InvalidName`], or a storage failure.
pub async fn create(
    access: &dyn AccessRepository,
    user: UserId,
    name: &str,
    now: i64,
) -> Result<(String, SignedInDevice), TokenError> {
    let name = checked_name(name).ok_or(TokenError::InvalidName)?;
    let device = ExtensionDevice {
        id: new_device_id(),
        name,
        // No application signed in: the user names the token after its client.
        client: String::new(),
        client_version: String::new(),
    };
    let token = format!("{PREFIX}{}", new_token());
    match access
        .issue_device_token(user, Extension::Mcp, &device, &token_digest(&token), now)
        .await
    {
        Ok(()) => {}
        Err(AccessError::NotConnected) => return Err(TokenError::NotConnected),
        Err(error) => return Err(TokenError::Access(error)),
    }
    Ok((
        token,
        SignedInDevice {
            device,
            created_at: now,
            signed_in_at: now,
            last_used_at: None,
        },
    ))
}

/// What a personal token opens at `now`: its user's rights, while its device stands, the
/// connection is on and the user active. Its use is recorded. A string without the prefix is
/// not looked up.
///
/// # Errors
///
/// A storage failure.
pub async fn grant_of_token(
    access: &dyn AccessRepository,
    token: &str,
    now: i64,
) -> Result<Option<Grant>, AccessError> {
    if !token.starts_with(PREFIX) {
        return Ok(None);
    }
    match access
        .device_of_token(Extension::Mcp, &token_digest(token))
        .await?
    {
        Some((user, device)) => open_device(access, Extension::Mcp, user, &device, now).await,
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_trimmed_and_bounded() {
        assert_eq!(
            checked_name("  Claude Code on my laptop \n").as_deref(),
            Some("Claude Code on my laptop")
        );
        assert_eq!(checked_name("a\u{7}b").as_deref(), Some("ab"));
        assert_eq!(checked_name("   "), None);
        assert_eq!(
            checked_name(&"é".repeat(NAME_LENGTH)).map(|name| name.len()),
            Some(128)
        );
        assert_eq!(checked_name(&"é".repeat(NAME_LENGTH + 1)), None);
    }
}
