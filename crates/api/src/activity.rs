//! What the server is doing in the background, on the official API: the files whose headers
//! are being read, whose packets are being measured, whose subtitles are being extracted and
//! whose seeking thumbnails are being made, and the films and series being matched.
//!
//! A library's admins and the owners also ask for that work, `runMediaTasks`: on a film, an
//! episode, every episode of a season or a series, or a whole library.
//!
//! An activity is listed while its work runs and gone the moment it ends, whatever its end. A
//! library's admins and the server's owners see those of its files and items; anyone else
//! sees none, as
//! a reader is not told why a library is not read either (`LibraryAnalysis.failure`).

// Resolvers are `async` even when they only read a field: async-graphql requires that shape,
// and `unused_async` does not know it.
#![allow(clippy::unused_async)]

use async_graphql::connection::{query, Connection, Edge, EmptyFields};
use async_graphql::{Context, Enum, InputObject, Object, Result, SimpleObject, ID};
use klapz_core::page::{Bound, Cursor};
use klapz_core::scan::{Activity, ActivityId, ActivityWork, MediaTask, TaskScope};
use klapz_core::RatingKey;

use crate::cursor::OpaqueCursor;
use crate::item::{Item, ITEM_TYPE};
use crate::library::{Library, LIBRARY_TYPE};
use crate::media::File;
use crate::node::GlobalId;
use crate::schema::ApiContext;
use crate::DateTime;

pub const ACTIVITY_TYPE: &str = "Activity";

/// What an activity does: to a file, or to a film or a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
#[graphql(name = "ActivityKind")]
pub enum ActivityKindType {
    /// Reading the file's headers: its tracks, codecs, declared durations and chapters. Every
    /// file a scan finds, and a file a player is about to play.
    MediaAnalysis,
    /// Measuring rates and duration over every packet of the file, which reads it whole.
    DeepAnalysis,
    /// Extracting the file's embedded subtitle tracks to files of their own.
    SubtitleExtraction,
    /// Making the thumbnails a player shows while seeking (a BIF).
    PreviewThumbnails,
    /// Matching a film or a series against its library's metadata provider, its seasons and
    /// episodes with it: searching it, fetching its record, downloading its images. What a
    /// scan finds without a record is matched once the scan has listed it, as many at once as
    /// the `matching.concurrency` setting says. Not done on files: `runMediaTasks` refuses it.
    MetadataMatching,
}

impl From<MediaTask> for ActivityKindType {
    fn from(task: MediaTask) -> Self {
        match task {
            MediaTask::Headers => Self::MediaAnalysis,
            MediaTask::Packets => Self::DeepAnalysis,
            MediaTask::Subtitles => Self::SubtitleExtraction,
            MediaTask::PreviewThumbnails => Self::PreviewThumbnails,
        }
    }
}

impl ActivityKindType {
    /// The task on files this kind names, when it names one.
    fn media_task(self) -> Option<MediaTask> {
        match self {
            Self::MediaAnalysis => Some(MediaTask::Headers),
            Self::DeepAnalysis => Some(MediaTask::Packets),
            Self::SubtitleExtraction => Some(MediaTask::Subtitles),
            Self::PreviewThumbnails => Some(MediaTask::PreviewThumbnails),
            Self::MetadataMatching => None,
        }
    }
}

/// Work the server is doing in the background, on a file or on a film or a series.
#[derive(Debug, Clone)]
pub struct ActivityObject(pub Activity);

#[allow(clippy::missing_errors_doc)]
#[Object(name = "Activity")]
impl ActivityObject {
    /// Globally unique, opaque identifier. It names this run of the work alone: the same work
    /// done again is another activity.
    pub async fn id(&self) -> ID {
        ID(GlobalId::encode(ACTIVITY_TYPE, self.0.id.get()))
    }

    /// What is being done.
    async fn kind(&self) -> ActivityKindType {
        match self.0.work {
            ActivityWork::File { task, .. } => task.into(),
            ActivityWork::Matching { .. } => ActivityKindType::MetadataMatching,
        }
    }

    /// The library of the file or the item.
    async fn library(&self, context: &Context<'_>) -> Result<Option<Library>> {
        crate::schema::load_library(context, self.0.section).await
    }

    /// The file worked on. Null once it is gone from the library, and for work on an item,
    /// `METADATA_MATCHING`.
    async fn file(&self, context: &Context<'_>) -> Result<Option<File>> {
        let ActivityWork::File { part, .. } = self.0.work else {
            return Ok(None);
        };
        Ok(crate::schema::readable_file(context, part).await?.map(File))
    }

    /// The film or episode the file is a version of, or the film or series being matched.
    /// Null once it is gone from the library.
    async fn item(&self, context: &Context<'_>) -> Result<Option<Item>> {
        let item = match self.0.work {
            ActivityWork::Matching { item } => item,
            ActivityWork::File { part, .. } => {
                let Some(file) = crate::schema::readable_file(context, part).await? else {
                    return Ok(None);
                };
                let Some(version) =
                    crate::schema::readable_version(context, file.version_id).await?
                else {
                    return Ok(None);
                };
                version.item_id
            }
        };
        Ok(crate::schema::readable_item(context, item)
            .await?
            .map(Item::from_domain))
    }

    /// When the work started.
    async fn started_at(&self) -> DateTime {
        DateTime::from_unix_seconds(self.0.started_at)
    }
}

pub type ActivityConnection = Connection<OpaqueCursor, ActivityObject, EmptyFields, EmptyFields>;

/// The activities the caller administers, oldest first, each kind of work as many at once as
/// its `analysis.concurrency.*` or `matching.concurrency` setting lets run.
pub(crate) async fn activities(
    context: &Context<'_>,
    after: Option<String>,
    before: Option<String>,
    first: Option<i32>,
    last: Option<i32>,
) -> Result<ActivityConnection> {
    let under_way = visible(context)?;
    query(
        after,
        before,
        first,
        last,
        |after: Option<OpaqueCursor>, before: Option<OpaqueCursor>, first, last| async move {
            let window = crate::schema::id_window(
                after.map(|cursor| cursor.0),
                before.map(|cursor| cursor.0),
                first,
                last,
            )?;
            let id = |cursor: &Option<Cursor>| cursor.as_ref().map(|cursor| cursor.id);
            let (after, before) = (id(&window.after), id(&window.before));
            let mut range: Vec<Activity> = under_way
                .into_iter()
                .filter(|activity| after.is_none_or(|after| activity.id.get() > after))
                .filter(|activity| before.is_none_or(|before| activity.id.get() < before))
                .collect();
            let (mut has_previous, mut has_next) = (false, false);
            match window.bound {
                Bound::First(count) => {
                    has_next = range.len() > count as usize;
                    range.truncate(count as usize);
                }
                Bound::Last(count) => {
                    let excess = range.len().saturating_sub(count as usize);
                    has_previous = excess > 0;
                    range.drain(..excess);
                }
            }
            let mut connection = Connection::new(has_previous, has_next);
            connection.edges.extend(range.into_iter().map(|activity| {
                Edge::new(
                    OpaqueCursor(Cursor::by_id(activity.id.get())),
                    ActivityObject(activity),
                )
            }));
            Ok::<_, async_graphql::Error>(connection)
        },
    )
    .await
}

/// Refetches an activity, while it runs and the caller may see it.
pub(crate) fn activity_node(context: &Context<'_>, key: i64) -> Result<Option<ActivityObject>> {
    Ok(visible(context)?
        .into_iter()
        .find(|activity| activity.id == ActivityId::new(key))
        .map(ActivityObject))
}

fn visible(context: &Context<'_>) -> Result<Vec<Activity>> {
    Ok(context
        .data::<ApiContext>()?
        .scans
        .activities()
        .into_iter()
        .filter(|activity| crate::access::can_edit(context, activity.section))
        .collect())
}

/// Why `runMediaTasks` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum RunMediaTasksErrorCode {
    /// No library or item the caller administers has this id.
    TargetNotFound,
    /// The library is of a kind whose files this server does not read: music, photos.
    UnsupportedKind,
    /// A kind of work that is not done on files was asked for: `METADATA_MATCHING`.
    NotAFileTask,
}

/// A request `runMediaTasks` refused, and where in the input the reason lies.
#[derive(Debug, Clone, SimpleObject)]
pub struct RunMediaTasksUserError {
    /// The path to the input field at fault.
    pub field: Vec<String>,
    /// What went wrong, for a person to read.
    pub message: String,
    /// What went wrong, for a program to branch on.
    pub code: RunMediaTasksErrorCode,
}

impl RunMediaTasksUserError {
    fn new(code: RunMediaTasksErrorCode) -> Self {
        let (message, field) = match code {
            RunMediaTasksErrorCode::TargetNotFound => ("no such library or item", "targetId"),
            RunMediaTasksErrorCode::UnsupportedKind => {
                ("this server does not read this library's files", "targetId")
            }
            RunMediaTasksErrorCode::NotAFileTask => (
                "matching is not done on files: it follows each scan, and matchItem matches one item",
                "kinds",
            ),
        };
        Self {
            field: vec!["input".to_owned(), field.to_owned()],
            message: message.to_owned(),
            code,
        }
    }
}

/// Work to do on files, now rather than when the queue comes to it.
#[derive(Debug, InputObject)]
pub struct RunMediaTasksInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// A library, as returned in `Library.id`, for every file of it; or a film, an episode, a
    /// season or a series, as returned in its `id`, for its files or those of its episodes.
    /// The caller must be an admin of the library or an owner.
    pub target_id: ID,
    /// What to do to each file; `MEDIA_ANALYSIS` when absent. Reading a file's headers again
    /// queues what they call for, as a scan does: its packets, subtitles and thumbnails, where
    /// the library's settings turn them on. `METADATA_MATCHING` is refused.
    pub kinds: Option<Vec<ActivityKindType>>,
}

/// What `runMediaTasks` did.
#[derive(Debug, SimpleObject)]
pub struct RunMediaTasksPayload {
    /// As given in the input.
    pub client_mutation_id: Option<String>,
    /// How many files the work was queued on. Each becomes an activity when its turn comes,
    /// before any work of its kind nobody asked for, whether or not the library's settings
    /// turn that kind on. What is already extracted for a file's content is not made again.
    pub queued_file_count: i32,
    /// Why the request was refused. Empty on success.
    pub user_errors: Vec<RunMediaTasksUserError>,
}

pub(crate) async fn run_media_tasks(
    context: &Context<'_>,
    input: RunMediaTasksInput,
) -> Result<RunMediaTasksPayload> {
    let refused = |code| RunMediaTasksPayload {
        client_mutation_id: input.client_mutation_id.clone(),
        queued_file_count: 0,
        user_errors: vec![RunMediaTasksUserError::new(code)],
    };
    let scope = match target(context, &input.target_id).await? {
        Ok(scope) => scope,
        Err(code) => return Ok(refused(code)),
    };
    let Some(mut tasks) = input
        .kinds
        .as_deref()
        .unwrap_or(&[ActivityKindType::MediaAnalysis])
        .iter()
        .map(|kind| kind.media_task())
        .collect::<Option<Vec<MediaTask>>>()
    else {
        return Ok(refused(RunMediaTasksErrorCode::NotAFileTask));
    };
    tasks.sort();
    tasks.dedup();
    let files = context
        .data::<ApiContext>()?
        .scans
        .request_tasks(scope, &tasks)
        .await?;
    Ok(RunMediaTasksPayload {
        client_mutation_id: input.client_mutation_id,
        queued_file_count: i32::try_from(files).unwrap_or(i32::MAX),
        user_errors: Vec::new(),
    })
}

/// The files `id` names, when the caller administers them.
async fn target(
    context: &Context<'_>,
    id: &ID,
) -> Result<std::result::Result<TaskScope, RunMediaTasksErrorCode>> {
    let not_found = Err(RunMediaTasksErrorCode::TargetNotFound);
    let Ok(decoded) = GlobalId::decode(id) else {
        return Ok(not_found);
    };
    match decoded.type_name.as_str() {
        LIBRARY_TYPE => {
            let Some(library) = crate::scan::administered(context, id).await? else {
                return Ok(not_found);
            };
            if !library.is_scannable() {
                return Ok(Err(RunMediaTasksErrorCode::UnsupportedKind));
            }
            Ok(Ok(TaskScope {
                section: library.section_id(),
                item: None,
            }))
        }
        ITEM_TYPE => {
            let item = crate::schema::readable_item(context, RatingKey::new(decoded.key))
                .await?
                .filter(|item| crate::access::can_edit(context, item.section_id));
            Ok(item.map_or(not_found, |item| {
                Ok(TaskScope {
                    section: item.section_id,
                    item: Some(item.id),
                })
            }))
        }
        _ => Ok(not_found),
    }
}
