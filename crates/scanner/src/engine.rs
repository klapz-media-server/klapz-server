//! Reading one file through ffprobe or ffmpeg, each run as a child of the server.
//!
//! Every child is killed when the future running it is dropped, so a caller bounds a read by
//! dropping it: a timeout, a cancelled scan.

mod artwork;
mod bif;
mod fingerprint;
mod frames;
mod identity;
mod loudness;
mod probe;
mod subtitles;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout, Command};

pub use artwork::{artwork, chapter_thumbs};
pub use bif::{preview_index, PreviewFrames, PreviewIndex};
pub use fingerprint::fingerprint;
pub use frames::frame_signals;
pub use identity::identify;
pub use loudness::loudness;
pub use probe::{analysis_from_ffprobe, measure, probe};
pub use subtitles::{
    decode_teletext, extract_subtitle, extract_subtitles, extract_subtitles_as, is_image,
    is_teletext, is_text, StreamCopy, SubtitleFormat, SubtitleTarget, SubtitleTrack,
};

use crate::report;

/// The external programs a run may start.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    /// A separate ffprobe. Without one, ffmpeg-plex's own runs as `ffmpeg -probe`.
    pub ffprobe: Option<PathBuf>,
    /// Where Plex's separately distributed codecs are, which Plex's own build needs.
    pub codecs: Option<PathBuf>,
}

impl Tools {
    /// The ffmpeg the server streams with ([`crate::transcoder::binary`]), and `KLAPZ_FFPROBE`.
    pub fn from_env() -> Self {
        Self {
            ffmpeg: crate::transcoder::binary(),
            ffprobe: std::env::var_os("KLAPZ_FFPROBE").map(PathBuf::from),
            codecs: std::env::var_os("KLAPZ_TRANSCODER_CODECS").map(PathBuf::from),
        }
    }

    fn ffprobe(&self) -> Command {
        if let Some(ffprobe) = &self.ffprobe {
            return Command::new(ffprobe);
        }
        let mut command = Command::new(&self.ffmpeg);
        command.arg("-probe");
        command
    }

    /// Whether ffprobe runs at all, without a file: what a server checks when it starts, so
    /// that a missing tool is told once rather than file after file.
    ///
    /// # Errors
    ///
    /// [`ScanError::Spawn`] when it cannot start, [`ScanError::ProbeUnsupported`] when the
    /// ffmpeg has no ffprobe of its own.
    pub async fn check(&self) -> Result<(), ScanError> {
        run("ffprobe", self.ffprobe().arg("-version"))
            .await
            .map(drop)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("cannot read {path}: {source}")]
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot start {tool}: {source}")]
    Spawn {
        tool: &'static str,
        source: std::io::Error,
    },
    /// The tool ran and refused the file: corrupt, truncated, or not media.
    #[error("{tool} could not read the media: {message}")]
    Unreadable { tool: &'static str, message: String },
    /// The ffmpeg run as ffprobe refuses `-probe`: a stock build, or an ffmpeg-plex older than
    /// v8.1.3-15, which carry no ffprobe of their own.
    #[error(
        "{program} has no ffprobe of its own (it refuses -probe): use ffmpeg-plex v8.1.3-15 or \
         later as KLAPZ_TRANSCODER, or set KLAPZ_FFPROBE to an ffprobe"
    )]
    ProbeUnsupported { program: String },
    #[error("{tool} printed something unexpected: {message}")]
    Output { tool: &'static str, message: String },
    #[error("the file has no track {0} of the kind asked for")]
    NoSuchTrack(u32),
    #[error("{0}")]
    Unsupported(String),
    #[error("output directory {path}: {source}")]
    OutputDirectory {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl ScanError {
    /// Whether the media is at fault rather than the tools or their environment, which the
    /// caller records against the file instead of retrying.
    pub fn is_media_fault(&self) -> bool {
        matches!(
            self,
            Self::Unreadable { .. } | Self::NoSuchTrack(_) | Self::Unsupported(_)
        )
    }

    /// Whether the tools cannot run at all, so that every file would fail the same way: the
    /// caller fixes its setup rather than blame or retry the file.
    pub fn is_tool_fault(&self) -> bool {
        matches!(self, Self::Spawn { .. } | Self::ProbeUnsupported { .. })
    }
}

/// What a tool's failure says: about the tool when ffmpeg refused to be ffprobe, about the
/// media otherwise. ffmpeg names the option it does not know and stops before reading anything.
fn failure(tool: &'static str, program: &OsStr, stderr: &[u8]) -> ScanError {
    let message = last_lines(stderr);
    if message.contains("Unrecognized option 'probe'") {
        ScanError::ProbeUnsupported {
            program: program.to_string_lossy().into_owned(),
        }
    } else {
        ScanError::Unreadable { tool, message }
    }
}

/// The input argument for ffmpeg and ffprobe. The `file:` protocol keeps a name such as
/// `concat:a|b` or `http:x` from being read as another protocol, and a name starting with `-`
/// from being read as an option.
fn input(path: &Path) -> OsString {
    let mut argument = OsString::from("file:");
    argument.push(path.as_os_str());
    argument
}

/// Runs a tool to completion, returning its standard output.
async fn run(tool: &'static str, command: &mut Command) -> Result<Vec<u8>, ScanError> {
    output(tool, command).await.map(|output| output.stdout)
}

/// Runs a tool to completion, returning what it wrote on both outputs: ffmpeg's filters and
/// progress report on standard error.
async fn output(
    tool: &'static str,
    command: &mut Command,
) -> Result<std::process::Output, ScanError> {
    let output = command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| ScanError::Spawn { tool, source })?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(failure(
            tool,
            command.as_std().get_program(),
            &output.stderr,
        ))
    }
}

/// A child whose standard output is read as it comes, for an output too large to hold.
struct Streaming {
    tool: &'static str,
    program: OsString,
    child: Child,
}

impl Streaming {
    fn spawn(tool: &'static str, command: &mut Command) -> Result<Self, ScanError> {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ScanError::Spawn { tool, source })?;
        Ok(Self {
            tool,
            program: command.as_std().get_program().to_owned(),
            child,
        })
    }

    fn stdout(&mut self) -> Result<ChildStdout, ScanError> {
        self.child.stdout.take().ok_or(ScanError::Output {
            tool: self.tool,
            message: "standard output was not captured".to_owned(),
        })
    }

    /// Waits for the end, after standard output was read to its end.
    async fn finish(mut self) -> Result<(), ScanError> {
        let mut stderr = Vec::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            // What the tool said is only for the error message; a failed read loses nothing.
            let _ = pipe.read_to_end(&mut stderr).await;
        }
        let status = self.child.wait().await.map_err(|source| ScanError::Spawn {
            tool: self.tool,
            source,
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(failure(self.tool, &self.program, &stderr))
        }
    }
}

/// The end of a tool's error output, where it says why it stopped.
fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// A directory the caller made for this run's files. It must exist: nothing here creates a
/// directory of its own, so it cannot be steered into making one somewhere unexpected.
fn output_directory(path: &Path) -> Result<PathBuf, ScanError> {
    let fail = |source| ScanError::OutputDirectory {
        path: path.to_owned(),
        source,
    };
    let directory = path.canonicalize().map_err(fail)?;
    if directory.is_dir() {
        Ok(directory)
    } else {
        Err(fail(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a directory",
        )))
    }
}

/// The produced file `name` in `directory`, with its size, after a tool wrote it.
fn produced(
    directory: &Path,
    name: String,
    role: report::FileRole,
) -> Result<report::ProducedFile, ScanError> {
    let path = directory.join(&name);
    let metadata = std::fs::metadata(&path).map_err(|source| ScanError::File { path, source })?;
    Ok(report::ProducedFile {
        name,
        size: metadata.len(),
        role,
    })
}

/// Seconds as ffmpeg reads them, to the millisecond.
/// A file's main picture: its first video track that is not a cover, the one `0:V:0` names.
#[derive(Debug)]
struct Picture {
    index: u32,
    codec: Option<String>,
    range: Range,
}

/// How a picture's brightness is coded, as far as drawing it as an SDR image goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Range {
    /// SDR, or what cannot be brought to it here: Dolby Vision with no base layer another
    /// decoder reads (profile 5), drawn as decoded.
    AsIs,
    Pq,
    Hlg,
}

impl Range {
    /// As the transcoder decides it: Dolby Vision by its base layer, the rest by transfer.
    fn of(video: Option<&report::VideoTrack>) -> Self {
        let Some(video) = video else {
            return Self::AsIs;
        };
        if let Some(dolby_vision) = &video.dolby_vision {
            return match dolby_vision.bl_compatibility_id {
                1 | 6 => Self::Pq,
                4 => Self::Hlg,
                _ => Self::AsIs,
            };
        }
        match video.color_transfer.as_deref() {
            Some("smpte2084") => Self::Pq,
            Some("arib-std-b67") => Self::Hlg,
            _ => Self::AsIs,
        }
    }
}

impl Picture {
    /// `None` for a file without one.
    async fn of(tools: &Tools, path: &Path) -> Result<Option<Self>, ScanError> {
        Ok(Self::among(probe::tracks(tools, path).await?))
    }

    fn among(tracks: Vec<report::Track>) -> Option<Self> {
        tracks
            .into_iter()
            .find(|track| {
                track.kind == report::TrackKind::Video && !track.disposition.attached_picture
            })
            .map(|track| Self {
                index: track.index,
                range: Range::of(track.video.as_ref()),
                codec: track.codec,
            })
    }

    /// The filters drawing an HDR picture as SDR, each preceded by a comma, to follow scaling
    /// where they cost least; empty for SDR. Without them a JPEG holds the PQ or HLG
    /// signal read as BT.709: grey and washed out. ffmpeg-plex's `tonemap` reads P010 in PQ
    /// and writes BT.709, with the transcoder's default curve; HLG is brought to PQ first.
    fn to_sdr(&self) -> &'static str {
        match self.range {
            Range::AsIs => "",
            Range::Pq => ",format=p010le,tonemap=tonemap=hable:desat=0",
            Range::Hlg => {
                ",zscale=transfer=smpte2084:primaries=bt2020:matrix=bt2020nc:npl=1000,\
                 format=p010le,tonemap=tonemap=hable:desat=0"
            }
        }
    }

    /// The input options naming the decoder to read it with, to go before `-i`. ffmpeg's own
    /// AV1 decoder only drives hardware, and fails on every frame without it; the transcoder
    /// names libdav1d for the same reason. Other codecs are left to ffmpeg.
    fn decoder(&self) -> Vec<String> {
        match self.codec.as_deref() {
            Some("av1") => vec![format!("-codec:{}", self.index), "libdav1d".to_owned()],
            _ => Vec::new(),
        }
    }
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ffmpeg_refusing_probe_is_the_tools_fault_not_the_media_s() {
        let stderr = b"ffmpeg version 8.0\nUnrecognized option 'probe'.\nError splitting the argument list: Option not found\n";
        let error = failure("ffprobe", OsStr::new("C:/bin/ffmpeg.exe"), stderr);
        assert!(
            matches!(&error, ScanError::ProbeUnsupported { program } if program == "C:/bin/ffmpeg.exe")
        );
        assert!(error.is_tool_fault());
        assert!(!error.is_media_fault());
        assert!(error.to_string().contains("KLAPZ_FFPROBE"));

        let corrupt = failure(
            "ffprobe",
            OsStr::new("ffmpeg"),
            b"file:x.mkv: Invalid data found when processing input\n",
        );
        assert!(corrupt.is_media_fault());
        assert!(!corrupt.is_tool_fault());
    }

    #[test]
    fn av1_is_read_with_dav1d_on_its_own_track_and_the_rest_left_to_ffmpeg() {
        let picture = |codec: &str| Picture {
            index: 2,
            codec: Some(codec.to_owned()),
            range: Range::AsIs,
        };
        assert_eq!(picture("av1").decoder(), ["-codec:2", "libdav1d"]);
        assert!(picture("h264").decoder().is_empty());
        assert!(Picture {
            index: 0,
            codec: None,
            range: Range::AsIs,
        }
        .decoder()
        .is_empty());
    }

    /// The tracks ffprobe printed for a file of the reference's library
    /// (`tests/fixtures/samples`).
    #[allow(clippy::unwrap_used)] // A fixture that cannot be read is the test failing.
    fn sample(name: &str) -> Vec<report::Track> {
        let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/samples")
            .join(name);
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(sample.join("file.json")).unwrap()).unwrap();
        let identity = serde_json::from_value(file["file"].clone()).unwrap();
        let output = std::fs::read(sample.join("ffprobe.json")).unwrap();
        probe::analysis_from_ffprobe(&output, identity)
            .unwrap()
            .tracks
    }

    #[allow(clippy::unwrap_used)] // Every sample here has a picture.
    fn picture_of(name: &str) -> Picture {
        Picture::among(sample(name)).unwrap()
    }

    const PQ_TO_SDR: &str = ",format=p010le,tonemap=tonemap=hable:desat=0";

    #[test]
    fn sdr_is_drawn_as_decoded() {
        for name in [
            // BT.709 stated.
            "fleabag-s02e01-repack-1080p-hdtv-h264-plutonium",
            // No transfer stated.
            "jurassic-world-fallen-kingdom-2018-multi-truefrench-1080p",
            // BT.601.
            "s01e03-bombad-bounty",
        ] {
            let picture = picture_of(name);
            assert_eq!(picture.range, Range::AsIs, "{name}");
            assert_eq!(picture.to_sdr(), "", "{name}");
        }
    }

    #[test]
    fn hdr10_is_tone_mapped() {
        let picture = picture_of("i-am-groot-s01e02-4k-multi-2160p-hdr-web-h265-extreme");
        assert_eq!(picture.range, Range::Pq);
        assert_eq!(picture.to_sdr(), PQ_TO_SDR);
    }

    #[test]
    fn dolby_vision_over_hdr10_is_tone_mapped_from_its_base_layer() {
        for (name, profile, base_layer) in [
            (
                "chernobyl-2019-s01-e04-2160p-uhd-dolby-vision-remux-hdr-hevc",
                7,
                6,
            ),
            (
                "the-bikeriders-2023-hybrid-multi-vff-2160p-10bit-4klight-dv",
                8,
                1,
            ),
            (
                "star-trek-discovery-s03e10-multi-hdr-dv-1080p-web-h265-fw",
                8,
                1,
            ),
        ] {
            let tracks = sample(name);
            let dolby_vision = tracks
                .iter()
                .find_map(|track| track.video.as_ref()?.dolby_vision)
                .map(|record| (record.profile, record.bl_compatibility_id));
            assert_eq!(dolby_vision, Some((profile, base_layer)), "{name}");
            let picture = Picture::among(tracks);
            assert_eq!(
                picture.map(|picture| picture.to_sdr()),
                Some(PQ_TO_SDR),
                "{name}"
            );
        }
    }

    #[test]
    fn a_cover_is_not_the_picture_tone_mapped() {
        // Dolby Vision 8.1, with a PNG cover as its last video track.
        let picture = picture_of("devil-in-ohio-s01e07-par-le-sang-1080p-dv-hdr-x265-amen");
        assert_eq!((picture.index, picture.range), (0, Range::Pq));
    }

    /// No file of the reference's library is HLG, Dolby Vision 5, 8.2 or 8.4: each is the
    /// HDR10 sample's track with only what tells them apart changed.
    #[test]
    fn hlg_and_the_other_dolby_vision_profiles_follow_their_base_layer() {
        #[allow(clippy::unwrap_used)] // The sample has a video track.
        let hdr10 = || {
            sample("i-am-groot-s01e02-4k-multi-2160p-hdr-web-h265-extreme")
                .into_iter()
                .find_map(|track| track.video)
                .unwrap()
        };
        let range_with = |change: &dyn Fn(&mut report::VideoTrack)| {
            let mut video = hdr10();
            change(&mut video);
            Range::of(Some(&video))
        };
        let dolby_vision = |profile, base_layer| report::DolbyVision {
            version_major: 1,
            version_minor: 0,
            profile,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: base_layer != 0,
            bl_compatibility_id: base_layer,
        };

        assert_eq!(
            range_with(&|video| video.color_transfer = Some("arib-std-b67".to_owned())),
            Range::Hlg
        );
        // 8.4: an HLG base layer, which the track states as its transfer too.
        assert_eq!(
            range_with(&|video| {
                video.color_transfer = Some("arib-std-b67".to_owned());
                video.dolby_vision = Some(dolby_vision(8, 4));
            }),
            Range::Hlg
        );
        // 8.2: an SDR base layer.
        assert_eq!(
            range_with(&|video| {
                video.color_transfer = Some("bt709".to_owned());
                video.dolby_vision = Some(dolby_vision(8, 2));
            }),
            Range::AsIs
        );
        // 5: no base layer another decoder reads, whatever the transfer says.
        assert_eq!(
            range_with(&|video| video.dolby_vision = Some(dolby_vision(5, 0))),
            Range::AsIs
        );
        assert_eq!(Range::of(None), Range::AsIs);

        let hlg = Picture {
            index: 0,
            codec: Some("hevc".to_owned()),
            range: Range::Hlg,
        };
        assert_eq!(
            hlg.to_sdr(),
            ",zscale=transfer=smpte2084:primaries=bt2020:matrix=bt2020nc:npl=1000,\
             format=p010le,tonemap=tonemap=hable:desat=0"
        );
    }
}
