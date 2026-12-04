//! The official klapz API: GraphQL.
//!
//! This is the project's primary interface, and the Plex REST surface is an adapter that
//! executes queries against this schema. That ordering is deliberate: it makes it impossible
//! for the Plex adapter to expose something the official API cannot, because the adapter has
//! no other source of data.
//!
//! Like any binding, this crate owns its wire types and maps them from `core`. It depends on
//! `core` and never on `klapz-db`.

pub mod access;
pub mod account;
pub mod activity;
pub mod artwork;
pub mod backdrop;
pub mod chapter;
pub mod closest;
pub mod collection;
pub mod common;
pub mod cursor;
pub mod date_time;
pub mod detection;
pub mod edit;
pub mod extra;
pub mod favorite;
pub mod filter;
pub mod history;
pub mod in_process;
pub mod int64;
pub mod item;
pub mod language;
pub mod library;
pub mod library_management;
pub mod loader;
pub mod marker;
pub mod mcp_oauth;
pub mod mcp_token;
pub mod media;
pub mod node;
pub mod play_queue;
pub mod playback;
pub mod playlist;
pub mod scan;
pub mod schema;
pub mod search;
pub mod server;
pub mod server_directories;
pub mod settings;
pub mod sidecar;
mod source_metadata;
pub mod stated;
pub mod stream;
pub mod tag;
pub mod theme;
pub mod translation;
pub mod user_rating;
pub mod watch;

pub use account::{Sessions, SESSION_COOKIE};
pub use cursor::{CursorError, OpaqueCursor};
pub use date_time::DateTime;
pub use filter::{ItemFilterInput, ItemOrder, ItemType, SortDirection};
pub use int64::Int64;
pub use item::{Episode, Item, ItemConnection, Movie, Season, Show};
pub use library::{Library, LibraryConnection, LibraryKind, Root};
pub use media::{File, Track, Version};
pub use node::{GlobalId, GlobalIdError};
pub use schema::{build_schema, ApiContext, ApiSchema, Node, Query};
pub use server::{Features, Server, Transcoder};
pub use tag::{
    Attachment, ExternalIdObject, ItemTags, PersonObject, RatingObject, RatingType, TagFilterInput,
    TagObject, TagType,
};
