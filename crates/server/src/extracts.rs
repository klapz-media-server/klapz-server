//! What the analysis makes out of a file's content — its subtitle tracks, its seeking
//! thumbnails — kept on disk by the file's content hash, so that every copy of a file shares
//! them and none is made twice:
//!
//! ```text
//! {KLAPZ_EXTRACTS_DIR}/{hash[..2]}/{hash}/index-sd.bif
//! {KLAPZ_EXTRACTS_DIR}/{hash[..2]}/{hash}/subtitles/stream-{track}.{extension}
//! ```
//!
//! Each is made in a working directory beside where it goes, and moved there once whole: what
//! is found in place is complete, and a run stopped halfway — dropped, or the server killed —
//! leaves a working directory that the next start removes.
//!
//! `/previews/{hash}/{ms}`, where the official API's `PreviewThumbnails.url` points, answers
//! the thumbnail shown nearest a time. As `/artwork/…`, it names what it serves by its content
//! alone: a content hash is published only to those who may read the file, and a stranger
//! cannot guess one.

use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as RoutePath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use klapz_core::files::FileLocation;
use klapz_core::scan::{
    AnalyzeError, ContentHash, Extraction, MediaExtractor, PreviewFrames, PreviewThumbnails,
};
use klapz_scanner::{PreviewIndex, Tools};

use crate::analyzer::{analyze_error, TimedOut};

/// Past this, extracting subtitles is dropped and its process killed: it reads the whole file,
/// as measuring its packets does.
const SUBTITLES_TIMEOUT: Duration = Duration::from_secs(600);

/// Past this, making thumbnails is dropped and its process killed: it decodes every key frame,
/// which a long film over a slow share takes a while to.
const THUMBNAILS_TIMEOUT: Duration = Duration::from_secs(1800);

/// The reference's `GenerateBIFFrameInterval`, in seconds.
const THUMBNAIL_INTERVAL_S: u32 = 2;

/// Where the thumbnails go in a content's directory: the name the reference gives its one
/// quality of index.
const PREVIEW_INDEX: &str = "index-sd.bif";

/// Where the subtitle tracks go in a content's directory.
const SUBTITLES: &str = "subtitles";

/// What a working directory's name ends with.
const WORKING: &str = ".partial";

#[derive(Debug)]
pub struct Extracts {
    root: PathBuf,
    tools: Tools,
    /// Tells apart the working directories of one process.
    runs: AtomicU64,
}

impl Extracts {
    /// The ffmpeg the server streams with, keeping what it makes below `root`.
    pub fn from_env(root: PathBuf) -> Self {
        Self {
            root,
            tools: Tools::from_env(),
            runs: AtomicU64::new(0),
        }
    }

    /// Removes the working directories a run that never ended left, two levels below the
    /// root, where they are made. What cannot be removed is left for the next start.
    pub async fn remove_leftovers(&self) {
        let root = self.root.clone();
        let removed = tokio::task::spawn_blocking(move || {
            let mut removed = 0_usize;
            for prefix in read_dirs(&root) {
                for content in read_dirs(&prefix) {
                    for working in read_dirs(&content) {
                        let is_working = working
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().ends_with(WORKING));
                        if is_working && std::fs::remove_dir_all(&working).is_ok() {
                            removed += 1;
                        }
                    }
                }
            }
            removed
        })
        .await
        .unwrap_or(0);
        if removed > 0 {
            tracing::info!(removed, "removed what unfinished extractions left");
        }
    }

    fn content_directory(&self, hash: &ContentHash) -> PathBuf {
        let hash = hash.as_str();
        self.root.join(&hash[..2]).join(hash)
    }

    /// The index of the thumbnails kept for a content, and where they are; `None` when none
    /// were made, or what is there cannot be read as what this server writes.
    async fn preview_index(&self, hash: &ContentHash) -> Option<(PreviewIndex, PathBuf)> {
        let path = self.content_directory(hash).join(PREVIEW_INDEX);
        match PreviewIndex::read(&path).await {
            Ok(index) => Some((index, path)),
            Err(klapz_scanner::ScanError::File { source, .. })
                if source.kind() == ErrorKind::NotFound =>
            {
                None
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot read preview thumbnails");
                None
            }
        }
    }

    /// The thumbnail shown nearest `at_ms`, a JPEG.
    async fn preview_picture(&self, hash: &ContentHash, at_ms: u64) -> Option<Vec<u8>> {
        let (index, path) = self.preview_index(hash).await?;
        match index.picture(&path, index.nearest(at_ms)).await {
            Ok(picture) => Some(picture),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot read a preview thumbnail");
                None
            }
        }
    }

    /// Runs `make` into a working directory of its own unless `name` is kept for this content
    /// already, then moves `from` — what it made, below the working directory — to `name`.
    async fn keep<F, Fut>(
        &self,
        hash: &ContentHash,
        name: &str,
        from: &str,
        timeout: Duration,
        make: F,
    ) -> Result<Extraction, AnalyzeError>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<(), klapz_scanner::ScanError>>,
    {
        let directory = self.content_directory(hash);
        let target = directory.join(name);
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            return Ok(Extraction::AlreadyKept);
        }
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(storage)?;
        let run = self.runs.fetch_add(1, Ordering::Relaxed);
        let working = directory.join(format!(".{name}-{}-{run}{WORKING}", std::process::id()));
        tokio::fs::create_dir(&working).await.map_err(storage)?;
        // Removed however the run ends, dropped included.
        let _cleanup = RemoveOnDrop(working.clone());
        tokio::time::timeout(timeout, make(working.clone()))
            .await
            .map_err(|_| AnalyzeError::Failed(Box::new(TimedOut(timeout))))?
            .map_err(analyze_error)?;
        let result = if from.is_empty() {
            working
        } else {
            working.join(from)
        };
        match tokio::fs::rename(&result, &target).await {
            Ok(()) => Ok(Extraction::Written),
            // A copy of the file, read meanwhile, put its own there first.
            Err(_) if tokio::fs::try_exists(&target).await.unwrap_or(false) => {
                Ok(Extraction::AlreadyKept)
            }
            Err(error) => Err(storage(error)),
        }
    }
}

#[async_trait::async_trait]
impl MediaExtractor for Extracts {
    async fn extract_subtitles(
        &self,
        file: &FileLocation,
        hash: &ContentHash,
    ) -> Result<Extraction, AnalyzeError> {
        let FileLocation::Local(path) = file;
        // The working directory itself becomes `subtitles`.
        self.keep(hash, SUBTITLES, "", SUBTITLES_TIMEOUT, |out| async move {
            klapz_scanner::extract_subtitles(&self.tools, path, &out)
                .await
                .map(drop)
        })
        .await
    }

    async fn generate_preview_thumbnails(
        &self,
        file: &FileLocation,
        hash: &ContentHash,
        frames: PreviewFrames,
    ) -> Result<Extraction, AnalyzeError> {
        let FileLocation::Local(path) = file;
        let frames = match frames {
            PreviewFrames::Every => klapz_scanner::PreviewFrames::Every,
            PreviewFrames::KeyFrames => klapz_scanner::PreviewFrames::KeyFrames,
        };
        self.keep(
            hash,
            PREVIEW_INDEX,
            PREVIEW_INDEX,
            THUMBNAILS_TIMEOUT,
            |out| async move {
                klapz_scanner::preview_index(&self.tools, path, THUMBNAIL_INTERVAL_S, frames, &out)
                    .await
                    .map(drop)
            },
        )
        .await
    }

    async fn preview_thumbnails(&self, hash: &ContentHash) -> Option<PreviewThumbnails> {
        let (index, _) = self.preview_index(hash).await?;
        Some(PreviewThumbnails {
            picture_count: u32::try_from(index.picture_count()).unwrap_or(u32::MAX),
            interval_ms: THUMBNAIL_INTERVAL_S * 1000,
        })
    }
}

/// A thumbnail never changes under its address, which names a content and a time.
const CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

/// `/previews/{hash}/{ms}`: the thumbnail of the content `hash` shown nearest `ms`
/// milliseconds in. The token middleware applies.
pub fn router(extracts: Arc<Extracts>) -> Router {
    Router::new()
        .route("/previews/{hash}/{at_ms}", get(preview))
        .with_state(extracts)
}

async fn preview(
    State(extracts): State<Arc<Extracts>>,
    RoutePath((hash, at_ms)): RoutePath<(String, String)>,
) -> Response {
    // Only the form the official API publishes: a name of any other shape is no path.
    let (Some(hash), Ok(at_ms)) = (ContentHash::parse(&hash), at_ms.parse::<u64>()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match extracts.preview_picture(&hash, at_ms).await {
        Some(picture) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, CACHE_CONTROL),
            ],
            picture,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The server's own disk failed, not the file: the file's task alone fails.
fn storage(error: std::io::Error) -> AnalyzeError {
    AnalyzeError::Failed(Box::new(error))
}

fn read_dirs(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        // Moved into place already, or never written to: either way, nothing is lost.
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != ErrorKind::NotFound {
                tracing::warn!(path = %self.0.display(), %error, "cannot remove a working directory");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn extracts(name: &str) -> (Extracts, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("klapz-extracts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let extracts = Extracts {
            root: root.clone(),
            tools: Tools {
                ffmpeg: "klapz-test-no-such-ffmpeg".into(),
                ffprobe: None,
                codecs: None,
            },
            runs: AtomicU64::new(0),
        };
        (extracts, root)
    }

    fn hash() -> ContentHash {
        ContentHash::parse(HASH).unwrap()
    }

    #[tokio::test]
    async fn what_is_kept_already_is_not_made_again() {
        let (extracts, root) = extracts("kept");
        let content = root.join("01").join(HASH);
        std::fs::create_dir_all(content.join(SUBTITLES)).unwrap();
        std::fs::write(content.join(PREVIEW_INDEX), b"BIF").unwrap();
        let file = FileLocation::Local(root.join("missing.mkv"));

        assert_eq!(
            extracts.extract_subtitles(&file, &hash()).await.unwrap(),
            Extraction::AlreadyKept
        );
        assert_eq!(
            extracts
                .generate_preview_thumbnails(&file, &hash(), PreviewFrames::Every)
                .await
                .unwrap(),
            Extraction::AlreadyKept,
            "no tool ran: none can here"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_run_that_fails_leaves_nothing_in_place() {
        let (extracts, root) = extracts("failed");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("film.mkv");
        std::fs::write(&path, b"not media").unwrap();
        let file = FileLocation::Local(path);
        let made = extracts.extract_subtitles(&file, &hash()).await;
        assert!(
            matches!(made, Err(AnalyzeError::Unavailable(_))),
            "{made:?}"
        );
        let content = root.join("01").join(HASH);
        assert_eq!(
            std::fs::read_dir(&content).unwrap().count(),
            0,
            "neither the result nor its working directory"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A BIF as the scan packs it: a picture every two seconds, each its number repeated.
    fn bif(pictures: u8) -> Vec<u8> {
        let data = 64 + (usize::from(pictures) + 1) * 8;
        let mut bytes = vec![0x89, 0x42, 0x49, 0x46, 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.resize(64, 0);
        bytes[12..16].copy_from_slice(&u32::from(pictures).to_le_bytes());
        let mut offset = u32::try_from(data).unwrap();
        for number in 0..pictures {
            bytes.extend_from_slice(&(u32::from(number) * 2).to_le_bytes());
            bytes.extend_from_slice(&offset.to_le_bytes());
            offset += u32::from(number) + 1;
        }
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        for number in 0..pictures {
            bytes.extend(std::iter::repeat_n(number, usize::from(number) + 1));
        }
        bytes
    }

    #[tokio::test]
    async fn a_content_s_thumbnail_is_served_nearest_the_time_asked() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (extracts, root) = extracts("previews");
        let content = root.join("01").join(HASH);
        std::fs::create_dir_all(&content).unwrap();
        std::fs::write(content.join(PREVIEW_INDEX), bif(3)).unwrap();
        assert_eq!(
            extracts.preview_thumbnails(&hash()).await,
            Some(PreviewThumbnails {
                picture_count: 3,
                interval_ms: 2_000
            })
        );
        let missing = ContentHash::parse(&"f".repeat(40)).unwrap();
        assert_eq!(extracts.preview_thumbnails(&missing).await, None);

        let app = router(Arc::new(extracts));
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                (status, body.to_vec())
            }
        };
        assert_eq!(
            get(format!("/previews/{HASH}/3100")).await,
            (StatusCode::OK, vec![2, 2, 2])
        );
        assert_eq!(
            get(format!("/previews/{HASH}/900")).await,
            (StatusCode::OK, vec![0])
        );
        for uri in [
            format!("/previews/{}/0", "f".repeat(40)),
            format!("/previews/{HASH}/-1"),
            "/previews/..%2F..%2Fsecret/0".to_owned(),
            "/previews/0123/0".to_owned(),
        ] {
            assert_eq!(get(uri.clone()).await.0, StatusCode::NOT_FOUND, "{uri}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_start_removes_the_working_directories_left_behind() {
        let (extracts, root) = extracts("leftovers");
        let content = root.join("01").join(HASH);
        let left = content.join(format!(".subtitles-1-0{WORKING}"));
        std::fs::create_dir_all(left.join("nested")).unwrap();
        std::fs::create_dir_all(content.join(SUBTITLES)).unwrap();
        extracts.remove_leftovers().await;
        assert!(!left.exists());
        assert!(content.join(SUBTITLES).exists(), "what is kept stays");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
