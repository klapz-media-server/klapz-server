//! Settings: the server's, for its owners, and each library's, for its admins and the owners.
//!
//! A setting is no `Node`: it is a value of the server or of a library, named by its key, and
//! lives on `Server.settings` and `Library.settings` as the transcoder's capabilities live on
//! `Server.transcoder`.

// Resolvers are `async` even when they only read a field: async-graphql requires that shape,
// and `unused_async` does not know it.
#![allow(clippy::unused_async)]

use async_graphql::connection::{query, Connection, Edge, EmptyFields};
use async_graphql::{Context, Enum, InputObject, Object, OutputType, Result, SimpleObject, ID};
use klapz_core::page::{Cursor, MAX_ITEMS};
use klapz_core::settings::{
    self, Rejected, Setting, SettingError, SettingKind, SettingScope, SettingUpdate, MAX_UPDATES,
};
use klapz_core::{now_epoch, SectionId};

use crate::access::UserObject;
use crate::cursor::OpaqueCursor;
use crate::library::{Library, LIBRARY_TYPE};
use crate::node::GlobalId;
use crate::schema::ApiContext;
use crate::{DateTime, Int64};

/// What values a setting takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum ServerSettingKind {
    /// One of the words in `choices`.
    Choice,
    /// A whole number between `minimum` and `maximum`, both included.
    Integer,
    /// `true` or `false`.
    Boolean,
    /// An address clients can be sent to: `http` or `https`, a host, perhaps a port, nothing
    /// after; in lower case. Empty for none.
    Address,
}

/// A setting and the value in force, as one object type for each scope: the descriptions are
/// the published schema's, and the same for both.
macro_rules! setting_object {
    ($(#[$meta:meta])* $object:ident, $name:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone)]
        pub struct $object(Setting);

        #[Object(name = $name)]
        impl $object {
            /// Dotted lower-case words naming it, the machinery it drives first, such as
            /// `transcoder.h264.preset`. What the mutation changing it takes.
            async fn key(&self) -> &str {
                self.0.definition.key
            }

            /// What it changes, in English.
            async fn description(&self) -> &str {
                self.0.definition.description
            }

            /// What values it takes.
            async fn kind(&self) -> ServerSettingKind {
                match self.0.definition.kind {
                    SettingKind::Choice(_) => ServerSettingKind::Choice,
                    SettingKind::Integer { .. } => ServerSettingKind::Integer,
                    SettingKind::Boolean => ServerSettingKind::Boolean,
                    SettingKind::Address => ServerSettingKind::Address,
                }
            }

            /// The value in force, in its canonical form: a choice as listed, a number in
            /// decimal, `true` or `false`.
            async fn value(&self) -> String {
                self.0.value()
            }

            /// The value in force while nobody chose one.
            async fn default_value(&self) -> &str {
                self.0.definition.default
            }

            /// Whether nobody chose a value, the default being in force. A value chosen is
            /// kept even when it equals the default.
            async fn is_default(&self) -> bool {
                self.0.stored.is_none()
            }

            /// The words a `CHOICE` takes, in the order the server lists them. Null for
            /// another kind.
            async fn choices(&self) -> Option<Vec<&str>> {
                match self.0.definition.kind {
                    SettingKind::Choice(choices) => Some(choices.to_vec()),
                    _ => None,
                }
            }

            /// The least value an `INTEGER` takes. Null for another kind.
            async fn minimum(&self) -> Option<Int64> {
                match self.0.definition.kind {
                    SettingKind::Integer { minimum, .. } => Some(Int64(minimum)),
                    _ => None,
                }
            }

            /// The greatest value an `INTEGER` takes. Null for another kind.
            async fn maximum(&self) -> Option<Int64> {
                match self.0.definition.kind {
                    SettingKind::Integer { maximum, .. } => Some(Int64(maximum)),
                    _ => None,
                }
            }

            /// When its value was last chosen. Null while the default is in force.
            async fn updated_at(&self) -> Option<DateTime> {
                self.0
                    .stored
                    .as_ref()
                    .map(|stored| stored.updated_at.into())
            }

            /// The user who last chose its value. Null while the default is in force, and
            /// when that account is gone.
            async fn updated_by(&self, context: &Context<'_>) -> Result<Option<UserObject>> {
                let Some(user) = self.0.stored.as_ref().and_then(|stored| stored.updated_by)
                else {
                    return Ok(None);
                };
                crate::access::user_node(context, user.get()).await
            }
        }
    };
}

setting_object!(
    /// A setting of the server, with the value in force.
    ServerSettingObject,
    "ServerSetting"
);

setting_object!(
    /// A setting of one library, with the value in force there.
    LibrarySettingObject,
    "LibrarySetting"
);

fn repository<'c>(context: &Context<'c>) -> Result<&'c dyn settings::SettingsRepository> {
    Ok(context.data::<ApiContext>()?.settings.as_ref())
}

/// A page of `listed`, which is short: every setting of a scope.
async fn page<T: OutputType>(
    listed: Vec<Setting>,
    wrap: fn(Setting) -> T,
    after: Option<String>,
    first: Option<i32>,
) -> Result<Connection<OpaqueCursor, T, EmptyFields, EmptyFields>> {
    query(
        after,
        None,
        first,
        None,
        |after: Option<OpaqueCursor>, _: Option<OpaqueCursor>, first, _| async move {
            let start = after.map_or(0, |cursor| {
                usize::try_from(cursor.0.id).map_or(0, |position| position + 1)
            });
            let count = first.unwrap_or(MAX_ITEMS as usize);
            if count > MAX_ITEMS as usize {
                return Err(async_graphql::Error::new(format!(
                    "a page of more than {MAX_ITEMS} is not served"
                )));
            }
            let mut connection = Connection::new(start > 0, listed.len() > start + count);
            connection
                .edges
                .extend(listed.into_iter().enumerate().skip(start).take(count).map(
                    |(position, setting)| {
                        Edge::new(
                            OpaqueCursor(Cursor::by_id(
                                i64::try_from(position).unwrap_or(i64::MAX),
                            )),
                            wrap(setting),
                        )
                    },
                ));
            Ok::<_, async_graphql::Error>(connection)
        },
    )
    .await
}

/// `Server.settings`: empty for anyone but an owner, as if the server had none.
pub(crate) async fn server_settings(
    context: &Context<'_>,
    namespace: Option<String>,
    after: Option<String>,
    first: Option<i32>,
) -> Result<Connection<OpaqueCursor, ServerSettingObject, EmptyFields, EmptyFields>> {
    let owner = crate::access::caller(context).is_some_and(klapz_core::Principal::is_owner);
    let listed = if owner {
        settings::settings(
            repository(context)?,
            SettingScope::Server,
            namespace.as_deref().map(str::trim),
        )
        .await?
    } else {
        Vec::new()
    };
    page(listed, ServerSettingObject, after, first).await
}

/// `Library.settings`: empty for anyone but its admins and the owners.
pub(crate) async fn library_settings(
    context: &Context<'_>,
    section: SectionId,
    namespace: Option<String>,
    after: Option<String>,
    first: Option<i32>,
) -> Result<Connection<OpaqueCursor, LibrarySettingObject, EmptyFields, EmptyFields>> {
    let listed = if crate::access::can_edit(context, section) {
        settings::settings(
            repository(context)?,
            SettingScope::Library(section),
            namespace.as_deref().map(str::trim),
        )
        .await?
    } else {
        Vec::new()
    };
    page(listed, LibrarySettingObject, after, first).await
}

/// Why a setting was not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum ServerSettingErrorCode {
    /// No setting has this key.
    UnknownSetting,
    /// The value is not one this setting takes.
    InvalidValue,
    /// The same key came twice in one change.
    RepeatedSetting,
    /// More than 100 settings came in one change.
    TooManySettings,
}

/// A problem with what was asked, as opposed to a failure of the server.
#[derive(Debug, Clone, SimpleObject)]
pub struct ServerSettingUserError {
    /// The input field at fault, as a path from the input's root: `["settings", "0", "value"]`.
    pub field: Vec<String>,
    /// What went wrong, for a person.
    pub message: String,
    /// What went wrong, for a program.
    pub code: ServerSettingErrorCode,
}

impl ServerSettingUserError {
    fn of(rejected: Rejected, updates: &[SettingUpdate]) -> Self {
        let key = &updates[rejected.index].key;
        let (field, code, message) = match rejected.error {
            SettingError::UnknownSetting => (
                "key",
                ServerSettingErrorCode::UnknownSetting,
                format!("no setting is named `{key}`"),
            ),
            SettingError::InvalidValue => (
                "value",
                ServerSettingErrorCode::InvalidValue,
                format!("`{key}` does not take this value"),
            ),
            SettingError::RepeatedSetting => (
                "key",
                ServerSettingErrorCode::RepeatedSetting,
                format!("`{key}` is named more than once"),
            ),
        };
        Self {
            field: vec![
                "settings".to_owned(),
                rejected.index.to_string(),
                field.to_owned(),
            ],
            message,
            code,
        }
    }

    fn too_many() -> Self {
        Self {
            field: vec!["settings".to_owned()],
            message: format!("a change names {MAX_UPDATES} settings at most"),
            code: ServerSettingErrorCode::TooManySettings,
        }
    }
}

/// One setting to change.
#[derive(Debug, InputObject)]
pub struct ServerSettingInput {
    /// The setting, as `ServerSetting.key` names it.
    pub key: String,
    /// Its new value, of its kind; surrounding blanks are ignored. Null to forget the value
    /// chosen, back to the default.
    pub value: Option<String>,
}

/// Settings to change together.
#[derive(Debug, InputObject)]
pub struct UpdateServerSettingsInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// Each setting at most once, 100 at most.
    pub settings: Vec<ServerSettingInput>,
}

/// What `updateServerSettings` did.
#[derive(Debug, SimpleObject)]
pub struct UpdateServerSettingsPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// The settings named, as they now are, in the order asked. Empty when nothing changed.
    pub settings: Vec<ServerSettingObject>,
    /// Why nothing changed: one setting refused, none is changed. Empty when all were.
    pub user_errors: Vec<ServerSettingUserError>,
}

fn updates(settings: &[ServerSettingInput]) -> Vec<SettingUpdate> {
    settings
        .iter()
        .map(|setting| SettingUpdate {
            key: setting.key.trim().to_owned(),
            value: setting.value.clone(),
        })
        .collect()
}

/// Applies `updates` in `scope`: the settings as they now are, or why none changed.
async fn apply(
    context: &Context<'_>,
    scope: SettingScope,
    updates: &[SettingUpdate],
) -> Result<std::result::Result<Vec<Setting>, Vec<ServerSettingUserError>>> {
    if updates.len() > MAX_UPDATES {
        return Ok(Err(vec![ServerSettingUserError::too_many()]));
    }
    let by = crate::access::require_caller(context)?.user;
    Ok(
        match settings::update_settings(repository(context)?, scope, updates, by, now_epoch())
            .await?
        {
            Ok(changed) => Ok(changed),
            Err(rejected) => Err(rejected
                .into_iter()
                .map(|rejected| ServerSettingUserError::of(rejected, updates))
                .collect()),
        },
    )
}

pub(crate) async fn update_server_settings(
    context: &Context<'_>,
    input: UpdateServerSettingsInput,
) -> Result<UpdateServerSettingsPayload> {
    crate::access::require_owner(context)?;
    let (settings, user_errors) =
        match apply(context, SettingScope::Server, &updates(&input.settings)).await? {
            Ok(changed) => (
                changed.into_iter().map(ServerSettingObject).collect(),
                Vec::new(),
            ),
            Err(user_errors) => (Vec::new(), user_errors),
        };
    Ok(UpdateServerSettingsPayload {
        client_mutation_id: input.client_mutation_id,
        settings,
        user_errors,
    })
}

/// Why a library's setting was not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum LibrarySettingErrorCode {
    /// No library the caller administers has this id.
    LibraryNotFound,
    /// No setting of a library has this key.
    UnknownSetting,
    /// The value is not one this setting takes.
    InvalidValue,
    /// The same key came twice in one change.
    RepeatedSetting,
    /// More than 100 settings came in one change.
    TooManySettings,
}

impl From<ServerSettingErrorCode> for LibrarySettingErrorCode {
    fn from(code: ServerSettingErrorCode) -> Self {
        match code {
            ServerSettingErrorCode::UnknownSetting => Self::UnknownSetting,
            ServerSettingErrorCode::InvalidValue => Self::InvalidValue,
            ServerSettingErrorCode::RepeatedSetting => Self::RepeatedSetting,
            ServerSettingErrorCode::TooManySettings => Self::TooManySettings,
        }
    }
}

/// A problem with what was asked of a library's settings.
#[derive(Debug, Clone, SimpleObject)]
pub struct LibrarySettingUserError {
    /// The input field at fault, as a path from the input's root: `["settings", "0", "value"]`.
    pub field: Vec<String>,
    /// What went wrong, for a person.
    pub message: String,
    /// What went wrong, for a program.
    pub code: LibrarySettingErrorCode,
}

impl From<ServerSettingUserError> for LibrarySettingUserError {
    fn from(error: ServerSettingUserError) -> Self {
        Self {
            field: error.field,
            message: error.message,
            code: error.code.into(),
        }
    }
}

/// One setting of a library to change.
#[derive(Debug, InputObject)]
pub struct LibrarySettingInput {
    /// The setting, as `LibrarySetting.key` names it.
    pub key: String,
    /// Its new value, of its kind; surrounding blanks are ignored. Null to forget the value
    /// chosen, back to the default.
    pub value: Option<String>,
}

/// Settings of one library to change together.
#[derive(Debug, InputObject)]
pub struct UpdateLibrarySettingsInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// The library, as returned in `Library.id`. The caller must be its admin or an owner.
    pub library_id: ID,
    /// Each setting at most once, 100 at most.
    pub settings: Vec<LibrarySettingInput>,
}

/// What `updateLibrarySettings` did.
#[derive(Debug, SimpleObject)]
pub struct UpdateLibrarySettingsPayload {
    /// The value the input carried.
    pub client_mutation_id: Option<String>,
    /// The library, when it was found.
    pub library: Option<Library>,
    /// The settings named, as they now are, in the order asked. Empty when nothing changed.
    pub settings: Vec<LibrarySettingObject>,
    /// Why nothing changed: one setting refused, none is changed. Empty when all were.
    pub user_errors: Vec<LibrarySettingUserError>,
}

pub(crate) async fn update_library_settings(
    context: &Context<'_>,
    input: UpdateLibrarySettingsInput,
) -> Result<UpdateLibrarySettingsPayload> {
    let refused = |library, user_errors| UpdateLibrarySettingsPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        library,
        settings: Vec::new(),
        user_errors,
    };
    let section = GlobalId::decode(&input.library_id)
        .ok()
        .filter(|decoded| decoded.type_name == LIBRARY_TYPE)
        .map(|decoded| SectionId::new(decoded.key))
        .filter(|section| crate::access::can_edit(context, *section));
    let library = match section {
        Some(section) => context
            .data::<ApiContext>()?
            .library
            .section(section)
            .await
            .ok()
            .map(Library::new),
        None => None,
    };
    let Some(library) = library else {
        return Ok(refused(
            None,
            vec![LibrarySettingUserError {
                field: vec!["libraryId".to_owned()],
                message: "no such library".to_owned(),
                code: LibrarySettingErrorCode::LibraryNotFound,
            }],
        ));
    };
    let updates: Vec<SettingUpdate> = input
        .settings
        .iter()
        .map(|setting| SettingUpdate {
            key: setting.key.trim().to_owned(),
            value: setting.value.clone(),
        })
        .collect();
    let scope = SettingScope::Library(library.section_id());
    Ok(match apply(context, scope, &updates).await? {
        Ok(changed) => UpdateLibrarySettingsPayload {
            client_mutation_id: input.client_mutation_id.clone(),
            library: Some(library),
            settings: changed.into_iter().map(LibrarySettingObject).collect(),
            user_errors: Vec::new(),
        },
        Err(user_errors) => refused(
            Some(library),
            user_errors.into_iter().map(Into::into).collect(),
        ),
    })
}
