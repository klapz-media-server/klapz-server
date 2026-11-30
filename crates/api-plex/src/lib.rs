//! Plex API binding.
//!
//! Translation only: parse the request, run a query against the official GraphQL API, shape
//! the response. Domain rules belong in `core`, and this crate depends on neither
//! `klapz-db` nor the repository ports — if a handler
//! needs data, the official GraphQL API must expose it. Converting media is the other thing
//! it binds, onto `klapz-transcoder`: bytes in and out, which is not a data source.

pub mod activities;
mod artwork;
pub mod auth;
mod autocomplete;
pub mod capabilities;
mod categories;
pub mod children;
pub mod client;
mod collections;
mod common;
pub mod container;
mod detection;
mod edit;
pub mod error;
mod extras;
mod filter_values;
pub mod gql;
pub mod gql_items;
mod history;
mod home;
mod hub_search;
pub mod hubs;
pub mod items;
pub mod language;
mod matching;
mod media_tasks;
// Generated tables, kept one per line: formatted, they would be 30,000 lines.
#[rustfmt::skip]
mod language_names;
pub mod listing;
mod livetv;
mod markers;
mod menus;
pub mod meta;
mod music;
mod nearest;
mod people;
pub mod photo;
mod play_queues;
mod playback;
mod playlists;
pub mod plex_tv;
mod postplay;
pub mod prefs;
pub mod providers;
mod rate;
mod related;
mod resolution;
pub mod response;
mod scan;
mod scrobble;
mod search;
pub mod sessions;
mod stream_labels;
pub mod stubs;
mod subtitles;
mod tags;
mod timeline;
mod tracks;
pub mod translations;
mod tree;
mod ultrablur;
pub mod updater;
mod user_state;
mod voice_search;
pub mod xml;

pub mod general;
mod library;

use std::sync::Arc;

use axum::Router;
use klapz_api::ApiSchema;
use klapz_core::ServerIdentity;
use klapz_transcoder::Transcoder;

/// What the adapter needs from the rest of the application.
///
/// Cloned per request, so everything in it is cheap to clone. Note what is absent: no
/// repository and no database handle. The adapter's only data source is the GraphQL schema,
/// which is what guarantees it cannot expose anything the official API does not.
#[derive(Clone)]
pub struct PlexState {
    pub identity: Arc<ServerIdentity>,
    pub schema: ApiSchema,
    pub transcoder: Arc<Transcoder>,
    /// Where items' images are kept; `None` serves none.
    pub artwork: Option<Arc<klapz_transcoder::artwork::ArtworkStore>>,
}

/// Written by hand because `async_graphql::Schema` has no `Debug`, and the workspace lints
/// require one on public types. The schema would be noise in a log anyway.
impl std::fmt::Debug for PlexState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlexState")
            .field("identity", &self.identity)
            .field("schema", &"<graphql schema>")
            .field("transcoder", &self.transcoder)
            .field("artwork", &self.artwork)
            .finish()
    }
}

impl PlexState {
    pub fn new(identity: ServerIdentity, schema: ApiSchema) -> Self {
        Self {
            identity: Arc::new(identity),
            schema,
            transcoder: Arc::default(),
            artwork: None,
        }
    }
}

/// The adapter's routes.
///
/// Authentication is applied by the caller: `server` wraps every HTTP surface with one
/// token middleware, so this router assumes a principal has already been attached and the
/// `Caller` extractors simply read it.
pub fn router(state: PlexState) -> Router {
    let routes = Router::new()
        .merge(general::router())
        .merge(artwork::router())
        .merge(matching::router())
        .merge(library::router())
        .merge(providers::router())
        .merge(sessions::router())
        .merge(history::router())
        .merge(updater::router())
        .merge(hubs::router())
        .merge(activities::router())
        .merge(search::router())
        .merge(hub_search::router())
        .merge(voice_search::router())
        .merge(autocomplete::router())
        .merge(play_queues::router())
        .merge(playlists::router())
        .merge(collections::router())
        .merge(related::router())
        .merge(postplay::router())
        .merge(home::router())
        .merge(user_state::router())
        .merge(tracks::router())
        .merge(tree::router())
        .merge(livetv::router())
        .merge(music::router())
        .merge(nearest::router())
        .merge(people::router())
        .merge(tags::router())
        .merge(markers::router())
        .merge(detection::router())
        .merge(extras::router())
        .merge(ultrablur::router())
        .merge(subtitles::router())
        .merge(scan::router())
        .merge(media_tasks::router())
        // Plex has paths whose segments literally start with a colon — `/:/prefs`,
        // `/:/timeline`, `/photo/:/transcode`. Axum 0.8 rejects those by default as a guard
        // against its own older `:param` syntax.
        //
        // Placed *after* the merges and applied to this one router on purpose: `merge` does
        // not carry the setting over, and routes added through it are re-validated with the
        // default rules. Our own parameters use the `{name}` form, which is unaffected.
        .without_v07_checks();

    let routes = rate::add_routes(scrobble::add_routes(timeline::add_routes(
        playback::add_routes(photo::add_routes(prefs::add_routes(
            activities::add_routes(routes),
        ))),
    )));

    // Added last so a real handler registered above always wins over its stub.
    stubs::add_routes(routes)
        .with_state(state)
        .layer(axum::middleware::from_fn(gql::run_as_caller))
}
