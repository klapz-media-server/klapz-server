//! Subtitles extracted whole, every track of a file a player can be given in one pass of the
//! transcoder: text in a text format, pictures as TTML.
//!
//! A player gets a whole track at once, on the media's timeline, whatever the stream it goes
//! with is doing: a seek or a change of quality restarts the stream's process but not this.
//! A stream's start extracts every text track of its file in the formats its player reads, and
//! what was extracted is kept on disk, in a directory per file below the subtitles' own, so
//! that switching to another track finds it ready. The extraction itself is
//! `klapz_scanner`'s, the one engine that reads a subtitle out of a file; this keeps where its
//! results go, shares a pass between whoever waits for it and prunes what nobody reads.
//!
//! A file's directory is named after its content's hash, so that what was extracted follows the
//! file through a rename and a changed file gets a directory of its own; a file without one is
//! named by its path, its size and modification time in each name. Translations are kept in
//! the same directory (`{source}_ai_{language}.srt`, `server::translations`) and are never
//! pruned: each one cost a provider's work.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use klapz_scanner::{StreamCopy, SubtitleTarget, SubtitleTrack, Tools};
use sha2::{Digest as _, Sha256};
use tokio::sync::{watch, Semaphore};
use tokio::task::AbortHandle;

use crate::plan::Track;
use crate::TranscodeError;

pub use klapz_scanner::{is_image, is_teletext, is_text, SubtitleFormat};

/// The most an extracted text subtitle may weigh. A film's run to some hundred kilobytes; ASS
/// karaoke a few megabytes.
const MAX_TEXT_BYTES: u64 = 32 * 1024 * 1024;

/// The most a TTML document of pictures may weigh: Daria's 74 subtitles in Base64 weigh 820
/// kilobytes, so a film's two thousand some 25 megabytes.
const MAX_TTML_BYTES: u64 = 128 * 1024 * 1024;

/// What every file's extracted subtitles may weigh together: a film's tracks weigh some hundred
/// kilobytes each, a broadcast's teletext stream kept as it is some 60 megabytes.
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How often the subtitles are brought back within their budget.
const PRUNE_EVERY: Duration = Duration::from_secs(10 * 60);

/// How what a pass is writing begins, and how old it is when no pass can still be writing it:
/// an older transcoder reads a whole file, which over a share takes minutes.
pub const PARTIAL: &str = ".partial-";
const ABANDONED_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// What a translation's name holds, which pruning never removes.
pub const TRANSLATION_MARK: &str = "_ai_";

/// Where in a content's directory the analysis keeps the tracks it extracted.
const ANALYSED: &str = "subtitles";

/// Where in a content's directory subtitles converted for a player are kept, within
/// [`MAX_CACHE_BYTES`].
const CONVERTED: &str = "converted";

/// Where in a content's directory its translations are kept, never pruned.
const TRANSLATIONS: &str = "translations";

const fn max_bytes(format: SubtitleFormat) -> u64 {
    match format {
        SubtitleFormat::Ttml => MAX_TTML_BYTES,
        SubtitleFormat::Ass | SubtitleFormat::WebVtt | SubtitleFormat::Srt => MAX_TEXT_BYTES,
    }
}

/// A file subtitles are extracted from: a media file, or a sidecar to convert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleSource {
    /// Already checked to lie within a library.
    pub path: PathBuf,
    /// Its content's hash, as the scan stored it.
    pub content_hash: Option<String>,
}

/// One track to extract and the file it goes to.
#[derive(Debug, Clone)]
struct Output {
    track: Track,
    format: SubtitleFormat,
    path: PathBuf,
    /// For a teletext track, where its stream is kept as it is, which it is decoded from.
    copy: Option<PathBuf>,
}

impl Output {
    fn target(&self) -> SubtitleTarget {
        SubtitleTarget {
            track: SubtitleTrack {
                index: self.track.index,
                codec: self.track.codec.clone(),
                teletext_page: self.track.teletext_page,
            },
            format: self.format,
            path: self.path.clone(),
        }
    }
}

/// Where an extraction stands.
#[derive(Debug, Clone)]
enum Extracted {
    Pending,
    /// On disk, at its place.
    Done(PathBuf),
    Failed,
}

/// The pass that extracts several tracks. Stopped when no extraction of it is left.
#[derive(Debug)]
struct Pass(AbortHandle);

impl Drop for Pass {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One track's subtitle, found on disk or extracted by a task of its own: reading a file
/// over a network share can take longer than a player waits for a request, and a request given
/// up must not take the work done so far with it. Every request waits for the same result.
#[derive(Debug)]
pub(crate) struct Extraction {
    result: watch::Receiver<Extracted>,
    /// None for one found on disk.
    pass: Option<Arc<Pass>>,
}

impl Extraction {
    fn cached(path: PathBuf) -> Self {
        let (_, result) = watch::channel(Extracted::Done(path));
        Self { result, pass: None }
    }

    /// Where the subtitle is once extracted.
    ///
    /// # Errors
    ///
    /// [`TranscodeError::SubtitleExtraction`] when the extraction failed or was stopped.
    pub(crate) async fn path(&self) -> Result<PathBuf, TranscodeError> {
        let mut result = self.result.clone();
        let outcome = result
            .wait_for(|extracted| !matches!(extracted, Extracted::Pending))
            .await
            .map_err(|_| TranscodeError::SubtitleExtraction)?
            .clone();
        match outcome {
            Extracted::Done(path) => Ok(path),
            Extracted::Pending | Extracted::Failed => Err(TranscodeError::SubtitleExtraction),
        }
    }

    /// The subtitle, read from disk once extracted.
    ///
    /// # Errors
    ///
    /// [`TranscodeError::SubtitleExtraction`] when the extraction failed or was stopped, or its
    /// file has since been pruned.
    pub(crate) async fn bytes(&self) -> Result<Vec<u8>, TranscodeError> {
        let path = self.path().await?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|_| TranscodeError::SubtitleExtraction)?;
        // What is read is what pruning keeps longest.
        let _ = tokio::task::spawn_blocking(move || touch(&path)).await;
        Ok(bytes)
    }

    fn running(&self) -> bool {
        matches!(&*self.result.borrow(), Extracted::Pending)
            && self.pass.as_ref().is_some_and(|pass| !pass.0.is_finished())
    }
}

fn touch(path: &Path) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn directories(directory: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The content hash a file's directory is named after, when it has one usable as a name: only
/// hexadecimal digits, so that what storage holds cannot name another directory.
fn usable_hash(source: &SubtitleSource) -> Option<&str> {
    source.content_hash.as_deref().filter(|hash| {
        !hash.is_empty() && hash.len() <= 128 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// A file's directory name: its content's hash, else a digest of its path.
fn directory_name(source: &SubtitleSource) -> String {
    usable_hash(source).map_or_else(
        || {
            let digest = Sha256::digest(source.path.as_os_str().as_encoded_bytes());
            format!("path-{}", hex(&digest[..16]))
        },
        str::to_ascii_lowercase,
    )
}

/// The directory of everything made out of a file's content, shared with the analysis:
/// `{root}/{name[..2]}/{name}`, as the server's extracts are laid out.
fn content_directory(root: &Path, source: &SubtitleSource) -> PathBuf {
    let name = directory_name(source);
    root.join(&name[..2]).join(name)
}

/// Where the analysis keeps a track it extracted as it is muxed, before any player asked:
/// read from there rather than from the file when it is the format asked.
fn analysed_path(
    root: &Path,
    source: &SubtitleSource,
    track: &Track,
    format: SubtitleFormat,
) -> Option<PathBuf> {
    usable_hash(source)?;
    if track.teletext_page.is_some() || format == SubtitleFormat::Ttml {
        return None;
    }
    Some(content_directory(root, source).join(ANALYSED).join(format!(
        "stream-{}.{}",
        track.index,
        format.extension()
    )))
}

/// The file as it stood, size and modification time, for a file named by its path: a file
/// changed is a new name, and the old one ages out. Nothing for a file named by its content.
fn file_stamp(source: &SubtitleSource, size: u64, modified: Option<SystemTime>) -> String {
    if usable_hash(source).is_some() {
        return String::new();
    }
    let modified = modified
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    format!("-{size}-{modified}")
}

/// Where a track's subtitle is kept: in its file's directory, under a name that tells the
/// track (and the teletext page decoded) and the format.
fn cache_path(
    root: &Path,
    source: &SubtitleSource,
    stamp: &str,
    track: &Track,
    format: SubtitleFormat,
) -> PathBuf {
    let page = track
        .teletext_page
        .map_or_else(String::new, |page| format!("-p{page}"));
    content_directory(root, source)
        .join(CONVERTED)
        .join(format!(
            "{}{page}{stamp}.{}",
            track.index,
            format.extension()
        ))
}

/// Where a teletext stream is kept as it is, beside its subtitles: every page in every format
/// is decoded from it without reading the file again, a page or a format asked later included.
fn copy_path(root: &Path, source: &SubtitleSource, stamp: &str, index: i32) -> PathBuf {
    content_directory(root, source)
        .join(CONVERTED)
        .join(format!("{index}-raw{stamp}.nut"))
}

/// Subtitles extracted, kept on disk across streams, users and restarts: a player changes track
/// by starting a new stream, and finds the one it switches to there. What is being extracted is
/// known in memory by the file it goes to, so that streams of the same file, whoever plays them,
/// wait for one pass rather than start another.
#[derive(Debug)]
pub(crate) struct Subtitles {
    slots: Arc<Semaphore>,
    root: PathBuf,
    running: Mutex<HashMap<PathBuf, Arc<Extraction>>>,
    pruned: Mutex<Option<Instant>>,
}

impl Subtitles {
    pub(crate) fn new(concurrent: usize, root: PathBuf) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(concurrent)),
            root,
            running: Mutex::default(),
            pruned: Mutex::default(),
        }
    }

    /// The directory `source`'s translations are kept in, beside what else is made of it.
    pub(crate) fn translations_directory(&self, source: &SubtitleSource) -> PathBuf {
        content_directory(&self.root, source).join(TRANSLATIONS)
    }

    /// The extraction of each of `wanted`, in its order: those on disk read from it, those
    /// being extracted shared, the others started together in one pass over `source`.
    pub(crate) async fn prepare(
        &self,
        tools: &Tools,
        source: &SubtitleSource,
        wanted: &[(Track, SubtitleFormat)],
    ) -> Vec<Arc<Extraction>> {
        let (size, modified) = match tokio::fs::metadata(&source.path).await {
            Ok(metadata) => (metadata.len(), metadata.modified().ok()),
            Err(_) => (0, None),
        };
        let stamp = file_stamp(source, size, modified);
        let mut located = Vec::with_capacity(wanted.len());
        for (track, format) in wanted {
            if let Some(path) = analysed_path(&self.root, source, track, *format) {
                if tokio::fs::metadata(&path).await.is_ok() {
                    located.push((track, *format, path, true));
                    continue;
                }
            }
            let path = cache_path(&self.root, source, &stamp, track, *format);
            let kept = tokio::fs::metadata(&path).await.is_ok();
            located.push((track, *format, path, kept));
        }

        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|_, extraction| extraction.running());
        let mut outputs: Vec<Output> = Vec::new();
        for (track, format, path, kept) in &located {
            let known = *kept
                || running.contains_key(path)
                || outputs.iter().any(|output| output.path == *path);
            if !known {
                outputs.push(Output {
                    track: (*track).clone(),
                    format: *format,
                    path: path.clone(),
                    copy: is_teletext(&track.codec)
                        .then(|| copy_path(&self.root, source, &stamp, track.index)),
                });
            }
        }
        if !outputs.is_empty() {
            let (senders, receivers): (Vec<_>, Vec<_>) = outputs
                .iter()
                .map(|_| watch::channel(Extracted::Pending))
                .unzip();
            let paths: Vec<PathBuf> = outputs.iter().map(|output| output.path.clone()).collect();
            let task = tokio::spawn(run_pass(
                tools.clone(),
                Arc::clone(&self.slots),
                source.path.clone(),
                outputs,
                senders,
            ));
            let pass = Arc::new(Pass(task.abort_handle()));
            for (path, result) in paths.into_iter().zip(receivers) {
                let extraction = Extraction {
                    result,
                    pass: Some(Arc::clone(&pass)),
                };
                running.insert(path, Arc::new(extraction));
            }
        }
        located
            .into_iter()
            .map(|(_, _, path, kept)| match running.get(&path) {
                Some(extraction) if !kept => Arc::clone(extraction),
                _ => Arc::new(Extraction::cached(path)),
            })
            .collect()
    }

    /// Keeps the subtitles within their budget, at most every [`PRUNE_EVERY`].
    pub(crate) async fn prune(&self) {
        {
            let mut pruned = self.pruned.lock().unwrap_or_else(PoisonError::into_inner);
            if pruned.is_some_and(|at| at.elapsed() < PRUNE_EVERY) {
                return;
            }
            *pruned = Some(Instant::now());
        }
        let root = self.root.clone();
        let pruning =
            tokio::task::spawn_blocking(move || prune(&root, MAX_CACHE_BYTES, ABANDONED_AFTER));
        if let Err(error) = pruning.await {
            tracing::warn!(%error, "could not prune the subtitles");
        }
    }
}

/// Across the content directories' converted subtitles, the one part of them that is a cache:
/// removes what passes left behind and the directories they emptied, then the least recently
/// read conversions until the rest weigh three quarters of `budget`, once past it. What the
/// analysis extracted and the translations are never removed, nor counted. Nothing younger than
/// `abandoned_after` but a subtitle is touched: a pass may still be writing it.
fn prune(root: &Path, budget: u64, abandoned_after: Duration) {
    let old = |modified: SystemTime| modified.elapsed().is_ok_and(|age| age >= abandoned_after);
    let mut kept = Vec::new();
    let converted = directories(root)
        .flat_map(|prefix| directories(&prefix))
        .map(|content| content.join(CONVERTED))
        .filter(|converted| converted.is_dir());
    for directory in converted {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut left = 0;
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let partial = name.starts_with(PARTIAL);
            if partial && old(modified) && std::fs::remove_file(entry.path()).is_ok() {
                continue;
            }
            left += 1;
            if !partial {
                kept.push((modified, metadata.len(), entry.path()));
            }
        }
        let emptied = directory
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(old);
        if left == 0 && emptied {
            let _ = std::fs::remove_dir(&directory);
        }
    }
    let mut weight: u64 = kept.iter().map(|(_, length, _)| length).sum();
    if weight <= budget {
        return;
    }
    kept.sort_unstable_by_key(|(modified, _, _)| *modified);
    for (_, length, path) in kept {
        if weight <= budget / 4 * 3 {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            weight -= length;
        }
    }
}

/// Extracts `outputs` in one pass, each first into a file of its own beside its place, then
/// moves each to its place and tells who waits for it.
async fn run_pass(
    tools: Tools,
    slots: Arc<Semaphore>,
    source: PathBuf,
    outputs: Vec<Output>,
    senders: Vec<watch::Sender<Extracted>>,
) {
    let pass = uuid::Uuid::new_v4().simple().to_string();
    let written: Vec<Output> = outputs
        .iter()
        .enumerate()
        .map(|(number, output)| Output {
            path: output.path.with_file_name(format!(
                "{PARTIAL}{pass}-{number}.{}",
                output.format.extension()
            )),
            ..output.clone()
        })
        .collect();
    let extracted = match slots.acquire_owned().await {
        Ok(_slot) => extract(&tools, &source, &written).await,
        Err(_) => Err(TranscodeError::SubtitleExtraction),
    };
    if let Err(error) = &extracted {
        tracing::warn!(%error, tracks = outputs.len(), "could not extract subtitles");
    }
    for ((output, written), sender) in outputs.iter().zip(&written).zip(senders) {
        let outcome = match &extracted {
            Ok(()) if keep(written, &output.path).await => Extracted::Done(output.path.clone()),
            _ => Extracted::Failed,
        };
        let _ = tokio::fs::remove_file(&written.path).await;
        // Nobody left to read one is no failure.
        let _ = sender.send(outcome);
    }
}

/// Moves what a pass wrote to `path`, unless it is missing or weighs more than a subtitle of
/// its format does. A rename, so that nobody reads half a file.
async fn keep(output: &Output, path: &Path) -> bool {
    let Ok(metadata) = tokio::fs::metadata(&output.path).await else {
        return false;
    };
    metadata.len() <= max_bytes(output.format)
        && tokio::fs::rename(&output.path, path).await.is_ok()
}

/// Runs the engine over the file once. A teletext track's stream is copied as it is in that
/// pass and kept, and its pages are decoded from the copy after it, all at once: a
/// broadcast's stream is interleaved with its video, so reading the file is what takes time,
/// and a stream carrying several pages, asked in several formats, is read once for all of
/// them. With its copy kept, the file is not read again.
///
/// # Errors
///
/// [`TranscodeError::Io`] when a directory cannot be made or a copy moved to its place,
/// [`TranscodeError::SubtitleExtraction`] when the engine fails.
async fn extract(tools: &Tools, source: &Path, outputs: &[Output]) -> Result<(), TranscodeError> {
    for output in outputs {
        if let Some(directory) = output.path.parent() {
            tokio::fs::create_dir_all(directory)
                .await
                .map_err(TranscodeError::Io)?;
        }
    }
    let (teletext, direct): (Vec<&Output>, Vec<&Output>) =
        outputs.iter().partition(|output| output.copy.is_some());
    // The copies missing, each written under a partial name until it is whole.
    let mut copied: Vec<(StreamCopy, &Path)> = Vec::new();
    for output in &teletext {
        let Some(kept) = output.copy.as_deref() else {
            continue;
        };
        if copied.iter().any(|(_, place)| *place == kept) {
            continue;
        }
        // Read now, so that pruning, which removes the least recently read first, leaves it.
        let owned = kept.to_path_buf();
        let found = tokio::task::spawn_blocking(move || touch(&owned))
            .await
            .is_ok_and(|touched| touched.is_ok());
        if found {
            continue;
        }
        let pass = uuid::Uuid::new_v4().simple();
        let copy = StreamCopy {
            index: output.track.index,
            path: kept.with_file_name(format!("{PARTIAL}{pass}.nut")),
        };
        copied.push((copy, kept));
    }
    let targets: Vec<SubtitleTarget> = direct.iter().map(|output| output.target()).collect();
    let streams: Vec<StreamCopy> = copied.iter().map(|(copy, _)| copy.clone()).collect();
    let mut ran = klapz_scanner::extract_subtitles_as(tools, source, &targets, &streams)
        .await
        .map_err(|error| extraction_failure(&error));
    for (copy, kept) in &copied {
        if ran.is_ok() {
            ran = tokio::fs::rename(&copy.path, kept)
                .await
                .map_err(TranscodeError::Io);
        }
        let _ = tokio::fs::remove_file(&copy.path).await;
    }
    if ran.is_ok() && !teletext.is_empty() {
        let pages: Vec<(SubtitleTarget, PathBuf)> = teletext
            .iter()
            .filter_map(|output| Some((output.target(), output.copy.clone()?)))
            .collect();
        ran = klapz_scanner::decode_teletext(tools, &pages)
            .await
            .map_err(|error| extraction_failure(&error));
    }
    ran
}

fn extraction_failure(error: &klapz_scanner::ScanError) -> TranscodeError {
    tracing::warn!(%error, "the subtitle engine failed");
    TranscodeError::SubtitleExtraction
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn track(codec: &str) -> Track {
        Track {
            teletext_page: None,
            index: 3,
            codec: codec.to_owned(),
            language: Some("fr".to_owned()),
            file: None,
            language_code: Some("fra".to_owned()),
        }
    }

    fn failing() -> Tools {
        Tools {
            ffmpeg: PathBuf::from("no-such-transcoder-anywhere"),
            ffprobe: None,
            codecs: None,
        }
    }

    fn named(path: &str) -> SubtitleSource {
        SubtitleSource {
            path: PathBuf::from(path),
            content_hash: None,
        }
    }

    fn hashed(path: &str, hash: &str) -> SubtitleSource {
        SubtitleSource {
            path: PathBuf::from(path),
            content_hash: Some(hash.to_owned()),
        }
    }

    fn scratch() -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("klapz-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn set_age(path: &Path, seconds: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn a_teletext_page_has_a_subtitle_of_its_own() {
        let mut teletext = track("dvb_teletext");
        let source = hashed("/m/a.ts", "ab12");
        let any = cache_path(Path::new("/t"), &source, "", &teletext, SubtitleFormat::Srt);
        teletext.teletext_page = Some(888);
        let page = cache_path(Path::new("/t"), &source, "", &teletext, SubtitleFormat::Srt);
        assert_eq!(page.file_name().unwrap(), "3-p888.srt");
        assert_ne!(page, any);
    }

    #[test]
    fn a_file_is_kept_under_its_contents_hash_and_otherwise_under_its_path() {
        let root = Path::new("/t");
        let film = hashed("/m/a.mkv", "C0FFEE");
        let place = |source: &SubtitleSource, stamp: &str, index: i32, format| {
            let mut track = track("subrip");
            track.index = index;
            cache_path(root, source, stamp, &track, format)
        };
        let base = place(&film, "", 3, SubtitleFormat::WebVtt);
        assert_eq!(
            base,
            root.join("c0")
                .join("c0ffee")
                .join("converted")
                .join("3.vtt")
        );
        // Renamed, the same content finds what was extracted.
        assert_eq!(
            place(&hashed("/n/b.mkv", "c0ffee"), "", 3, SubtitleFormat::WebVtt),
            base
        );
        assert_eq!(file_stamp(&film, 10, None), "");
        // Without a hash, or with one that is not a name, the path and the file as it stood.
        for source in [named("/m/a.mkv"), hashed("/m/a.mkv", "../../etc")] {
            let stamp = file_stamp(&source, 10, None);
            assert_eq!(stamp, "-10-0");
            let path = place(&source, &stamp, 3, SubtitleFormat::WebVtt);
            let directory = path
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy();
            assert!(directory.starts_with("path-"), "{directory}");
            assert_eq!(path.file_name().unwrap(), "3-10-0.vtt");
        }
        assert_ne!(
            directory_name(&named("/m/a.mkv")),
            directory_name(&named("/m/b.mkv"))
        );
        // A teletext stream kept as it is, beside the subtitles decoded from it.
        let copy = copy_path(root, &film, "", 0);
        assert_eq!(
            copy,
            root.join("c0")
                .join("c0ffee")
                .join("converted")
                .join("0-raw.nut")
        );
    }

    #[tokio::test]
    async fn every_reader_gets_the_one_outcome_of_an_extraction() {
        let subtitles = Subtitles::new(1, scratch());
        let wanted = [(track("subrip"), SubtitleFormat::WebVtt)];
        let prepared = subtitles
            .prepare(&failing(), &named("film.mkv"), &wanted)
            .await;
        assert_eq!(prepared.len(), 1);
        let extraction = &prepared[0];
        let (first, second) = tokio::join!(extraction.bytes(), extraction.bytes());
        assert!(matches!(first, Err(TranscodeError::SubtitleExtraction)));
        assert!(matches!(second, Err(TranscodeError::SubtitleExtraction)));
        // Read again once over, it answers at once.
        assert!(extraction.bytes().await.is_err());
    }

    #[tokio::test]
    async fn one_pass_extracts_every_missing_track_and_every_stream_shares_it() {
        // No slot: the pass waits, still running, for the whole test.
        let subtitles = Subtitles::new(0, scratch());
        let mut other = track("ass");
        other.index = 4;
        let wanted = [
            (track("subrip"), SubtitleFormat::WebVtt),
            (other.clone(), SubtitleFormat::Ass),
            // Asked twice, extracted once.
            (track("subrip"), SubtitleFormat::WebVtt),
        ];
        let source = named("film.mkv");
        let first = subtitles.prepare(&failing(), &source, &wanted).await;
        assert_eq!(first.len(), 3);
        assert!(Arc::ptr_eq(&first[0], &first[2]));
        assert!(first[0].pass.is_some());
        // Another user's stream of the same file, on the other track, waits for the same pass.
        let again = subtitles
            .prepare(&failing(), &source, &[(other, SubtitleFormat::Ass)])
            .await;
        assert!(Arc::ptr_eq(&again[0], &first[1]));
    }

    #[tokio::test]
    async fn a_subtitle_on_disk_is_read_from_it_without_a_pass() {
        let root = scratch();
        let subtitles = Subtitles::new(0, root.clone());
        let source = hashed("film.mkv", "abc");
        let path = cache_path(&root, &source, "", &track("subrip"), SubtitleFormat::Srt);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"1\n00:00:01,000 --> 00:00:02,000\nX\n").unwrap();
        let prepared = subtitles
            .prepare(
                &failing(),
                &source,
                &[(track("subrip"), SubtitleFormat::Srt)],
            )
            .await;
        assert!(prepared[0].pass.is_none());
        assert!(prepared[0].bytes().await.unwrap().ends_with(b"X\n"));
        assert_eq!(
            subtitles.translations_directory(&source),
            root.join("ab").join("abc").join("translations")
        );
    }

    #[tokio::test]
    async fn what_the_analysis_extracted_is_read_in_its_own_format_without_a_pass() {
        let root = scratch();
        let subtitles = Subtitles::new(0, root.clone());
        let source = hashed("film.mkv", "abc");
        let analysed = root.join("ab").join("abc").join("subtitles");
        std::fs::create_dir_all(&analysed).unwrap();
        std::fs::write(
            analysed.join("stream-3.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nY\n",
        )
        .unwrap();
        let prepared = subtitles
            .prepare(
                &failing(),
                &source,
                &[
                    (track("subrip"), SubtitleFormat::Srt),
                    (track("subrip"), SubtitleFormat::WebVtt),
                ],
            )
            .await;
        assert!(prepared[0].pass.is_none());
        assert!(prepared[0].bytes().await.unwrap().ends_with(b"Y\n"));
        // Another format is converted from the file, as before.
        assert!(prepared[1].pass.is_some());
    }

    #[test]
    fn pruning_removes_abandoned_passes_and_the_least_recently_read_past_the_budget() {
        let root = scratch();
        let content = root.join("aa").join("aa00");
        let film = content.join("converted");
        std::fs::create_dir_all(&film).unwrap();
        for (name, age) in [("3.vtt", 300), ("4.vtt", 200), ("5.vtt", 100)] {
            std::fs::write(film.join(name), [0u8; 100]).unwrap();
            set_age(&film.join(name), age);
        }
        // The oldest of all, and heavier than the budget: a translation and what the analysis
        // extracted stay.
        for kept in ["translations", "subtitles"] {
            std::fs::create_dir_all(content.join(kept)).unwrap();
            let kept_file = content.join(kept).join("3_ai_fr.srt");
            std::fs::write(&kept_file, [0u8; 1000]).unwrap();
            set_age(&kept_file, 400);
        }
        let gone = film.join(format!("{PARTIAL}x-0.vtt"));
        std::fs::write(&gone, b"half").unwrap();
        set_age(&gone, 100);

        // 300 bytes for a budget of 250: down to 187, the oldest two go.
        prune(&root, 250, Duration::from_secs(50));
        let mut left: Vec<String> = std::fs::read_dir(&film)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["5.vtt"]);
        assert!(content.join("translations").join("3_ai_fr.srt").exists());
        assert!(content.join("subtitles").join("3_ai_fr.srt").exists());

        // Within the budget, a pass still writing is left alone.
        let running = film.join(format!("{PARTIAL}y-0.vtt"));
        std::fs::write(&running, b"half").unwrap();
        prune(&root, 250, Duration::from_secs(50));
        assert!(running.exists());
    }
}
