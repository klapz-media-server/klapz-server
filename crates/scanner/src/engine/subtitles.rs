//! Subtitle tracks extracted to files of their own, in the text formats players read or, for
//! pictures, as TTML: the one way the server gets at a subtitle's content, whether a player is
//! waiting for it or a translation starts from it.
//!
//! A pass reads the file once for every track asked of it. A broadcast's teletext is read in
//! two steps: its stream copied as it is in the pass, then each page decoded from the copy, so
//! that another page or format asked later never reads the file again. Every file is written
//! where the caller says; choosing where, sharing a pass and keeping what was extracted are
//! the caller's.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::engine::{input, run, ScanError, Tools};

/// A format a subtitle is extracted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubtitleFormat {
    Ass,
    WebVtt,
    Srt,
    /// TTML holding pictures: IMSC1 Image's regions, each image in Base64 in the document, as
    /// ffmpeg-plex's `imsc_image` muxer writes them from v8.1.3-69.
    Ttml,
}

/// Whether a track of this codec is text ffmpeg converts into any of the text formats.
#[must_use]
pub fn is_text(codec: &str) -> bool {
    matches!(
        codec,
        "srt" | "subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "vtt" | "text"
    )
}

/// Whether a track of this codec is a broadcast's teletext, whose subtitles libzvbi decodes
/// into text from one of its pages. Not text to every command: only extraction decodes it as
/// such, so it is neither burned in nor drawn with libass.
#[must_use]
pub fn is_teletext(codec: &str) -> bool {
    matches!(codec, "dvb_teletext")
}

/// Whether a track of this codec is pictures, from a Blu-ray, a DVD or a broadcast.
#[must_use]
pub fn is_image(codec: &str) -> bool {
    matches!(
        codec,
        "pgs"
            | "hdmv_pgs_subtitle"
            | "vobsub"
            | "dvd_subtitle"
            | "dvdsub"
            | "dvb_subtitle"
            | "dvbsub"
            | "xsub"
    )
}

impl SubtitleFormat {
    /// Whether a track of this codec converts into this format: text into text, pictures into
    /// TTML.
    #[must_use]
    pub fn holds(self, codec: &str) -> bool {
        match self {
            Self::Ttml => is_image(codec),
            Self::Ass | Self::WebVtt | Self::Srt => is_text(codec) || is_teletext(codec),
        }
    }

    /// The format a track already is, for those whose packets go into a file of it untouched.
    #[must_use]
    pub fn of_codec(codec: &str) -> Option<Self> {
        match codec {
            "ass" => Some(Self::Ass),
            "webvtt" | "vtt" => Some(Self::WebVtt),
            "srt" | "subrip" => Some(Self::Srt),
            _ => None,
        }
    }

    /// The name of ffmpeg's encoder for it.
    const fn encoder(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::WebVtt => "webvtt",
            Self::Srt => "subrip",
            Self::Ttml => "imsc_image",
        }
    }

    /// The name of ffmpeg's muxer for it.
    const fn muxer(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::WebVtt => "webvtt",
            Self::Srt => "srt",
            Self::Ttml => "imsc_image",
        }
    }

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::WebVtt => "vtt",
            Self::Srt => "srt",
            Self::Ttml => "ttml",
        }
    }

    /// As players and DASH manifests name it.
    #[must_use]
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Ass => "text/x-ssa",
            Self::WebVtt => "text/vtt",
            Self::Srt => "application/x-subrip",
            Self::Ttml => "application/ttml+xml",
        }
    }
}

/// A subtitle track of the file read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// The index ffmpeg maps it by; 0 for a sidecar file, which is its own input.
    pub index: i32,
    pub codec: String,
    /// The page a teletext track's subtitles are decoded from; `None` for every subtitle page.
    pub teletext_page: Option<u16>,
}

/// One track to extract, in one format, into `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTarget {
    pub track: SubtitleTrack,
    pub format: SubtitleFormat,
    pub path: PathBuf,
}

/// A teletext stream copied as it is from the file, which its pages are decoded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCopy {
    pub index: i32,
    pub path: PathBuf,
}

/// The options every pass starts with.
fn common_arguments() -> Vec<String> {
    [
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-analyzeduration",
        "20000000",
        "-probesize",
        "20000000",
    ]
    .iter()
    .map(ToString::to_string)
    .collect()
}

/// How `target` is written once its track is mapped: copied when the track already is the
/// format asked, converted otherwise. `-n`: a pass never overwrites a file.
fn output_arguments(arguments: &mut Vec<String>, target: &SubtitleTarget) {
    let codec = if SubtitleFormat::of_codec(&target.track.codec) == Some(target.format) {
        "copy"
    } else {
        target.format.encoder()
    };
    arguments.extend([
        "-codec:0".to_owned(),
        codec.to_owned(),
        "-f".to_owned(),
        target.format.muxer().to_owned(),
    ]);
    if target.format == SubtitleFormat::Ttml {
        // One file, as every other format is kept and served, rather than one per picture.
        arguments.extend(["-embed_images".to_owned(), "1".to_owned()]);
    }
    arguments.push(format!("file:{}", target.path.display()));
}

/// The command reading `source` once: every one of `targets` into its own file, and each of
/// `copies` as it is. Every file is named `file:…`, so that no name is read as an option or a
/// protocol.
fn extraction_arguments(
    source: &Path,
    targets: &[SubtitleTarget],
    copies: &[StreamCopy],
) -> Vec<String> {
    let mut arguments = common_arguments();
    arguments.extend(["-n".to_owned(), "-i".to_owned()]);
    arguments.push(input(source).to_string_lossy().into_owned());
    for target in targets {
        arguments.extend(["-map".to_owned(), format!("0:{}", target.track.index)]);
        output_arguments(&mut arguments, target);
    }
    for copy in copies {
        // NUT keeps the timestamps as the source's reader shifted them, which the pages'
        // pass then reads as they are (`-copyts`): its cues fall where a direct decode's do.
        arguments.extend([
            "-map".to_owned(),
            format!("0:{}", copy.index),
            "-codec:0".to_owned(),
            "copy".to_owned(),
            "-f".to_owned(),
            "nut".to_owned(),
            format!("file:{}", copy.path.display()),
        ]);
    }
    arguments
}

/// The command decoding each teletext page from its stream's copy: an input per page, since
/// libzvbi's options (text rather than the pictures of the page, the page the subtitles are
/// on) belong to a decoder, and a decoder to an input's stream. A page shows until it changes,
/// so its subtitles come with no end: each is ended where the next begins, the page cleared
/// included.
fn teletext_arguments(pages: &[(SubtitleTarget, PathBuf)]) -> Vec<String> {
    let mut arguments = common_arguments();
    arguments.extend(["-n".to_owned(), "-copyts".to_owned()]);
    for (target, copy) in pages {
        // A track scanned before its pages were known: every subtitle page.
        let page = target
            .track
            .teletext_page
            .map_or_else(|| "subtitle".to_owned(), |page| page.to_string());
        arguments.extend([
            "-txt_format:0".to_owned(),
            "text".to_owned(),
            "-txt_page:0".to_owned(),
            page,
            "-fix_sub_duration:0".to_owned(),
            "-i".to_owned(),
            format!("file:{}", copy.display()),
        ]);
    }
    for (input, (target, _)) in pages.iter().enumerate() {
        arguments.extend(["-map".to_owned(), format!("{input}:0")]);
        output_arguments(&mut arguments, target);
    }
    arguments
}

fn command(tools: &Tools, arguments: Vec<String>) -> Command {
    let mut command = Command::new(&tools.ffmpeg);
    command.args(arguments);
    if let Some(codecs) = &tools.codecs {
        command.env(
            "FFMPEG_EXTERNAL_LIBS",
            crate::transcoder::external_libs_value(codecs),
        );
    }
    command
}

/// Reads `source` once: each of `targets` into its file, and each of `copies` — a teletext
/// stream as it is, for [`decode_teletext`]. A `WebVTT` file loses the `X-TIMESTAMP-MAP` Plex's
/// build writes.
///
/// # Errors
///
/// [`ScanError::Spawn`] when ffmpeg cannot start, [`ScanError::Unreadable`] when it refuses
/// the file or a track.
pub async fn extract_subtitles(
    tools: &Tools,
    source: &Path,
    targets: &[SubtitleTarget],
    copies: &[StreamCopy],
) -> Result<(), ScanError> {
    if targets.is_empty() && copies.is_empty() {
        return Ok(());
    }
    run(
        "ffmpeg",
        &mut command(tools, extraction_arguments(source, targets, copies)),
    )
    .await?;
    clean_webvtt(targets).await
}

/// Decodes each target, a teletext page, from the copy of its stream beside it.
///
/// # Errors
///
/// As [`extract_subtitles`].
pub async fn decode_teletext(
    tools: &Tools,
    pages: &[(SubtitleTarget, PathBuf)],
) -> Result<(), ScanError> {
    if pages.is_empty() {
        return Ok(());
    }
    run("ffmpeg", &mut command(tools, teletext_arguments(pages))).await?;
    let targets: Vec<SubtitleTarget> = pages.iter().map(|(target, _)| target.clone()).collect();
    clean_webvtt(&targets).await
}

async fn clean_webvtt(targets: &[SubtitleTarget]) -> Result<(), ScanError> {
    for target in targets {
        if target.format != SubtitleFormat::WebVtt {
            continue;
        }
        let fail = |source| ScanError::File {
            path: target.path.clone(),
            source,
        };
        let bytes = tokio::fs::read(&target.path).await.map_err(fail)?;
        tokio::fs::write(&target.path, without_timestamp_map(bytes))
            .await
            .map_err(fail)?;
    }
    Ok(())
}

/// The file without the `X-TIMESTAMP-MAP` header Plex's build writes, which ties cues to the
/// clock of HLS's MPEG-TS segments: a player honoring it beside a whole file shifts every cue by
/// the 10 seconds it states.
fn without_timestamp_map(bytes: Vec<u8>) -> Vec<u8> {
    const HEADER: &[u8] = b"\nX-TIMESTAMP-MAP=";
    let Some(start) = bytes
        .windows(HEADER.len())
        .position(|window| window == HEADER)
    else {
        return bytes;
    };
    // Only within the header block, which the first blank line ends.
    if bytes[..start].windows(2).any(|pair| pair == b"\n\n") {
        return bytes;
    }
    let end = bytes[start + 1..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(bytes.len(), |at| start + 1 + at);
    [&bytes[..start], &bytes[end..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(codec: &str) -> SubtitleTrack {
        SubtitleTrack {
            index: 3,
            codec: codec.to_owned(),
            teletext_page: None,
        }
    }

    fn target(track: SubtitleTrack, format: SubtitleFormat, path: &str) -> SubtitleTarget {
        SubtitleTarget {
            track,
            format,
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn pictures_convert_into_ttml_alone_and_text_into_the_text_formats() {
        assert!(SubtitleFormat::Ttml.holds("hdmv_pgs_subtitle"));
        assert!(SubtitleFormat::Ttml.holds("dvd_subtitle"));
        assert!(!SubtitleFormat::Ttml.holds("subrip"));
        assert!(!SubtitleFormat::WebVtt.holds("pgs"));
        assert!(SubtitleFormat::Ass.holds("mov_text"));
        // Teletext's subtitles decode into text, never into pictures.
        assert!(SubtitleFormat::WebVtt.holds("dvb_teletext"));
        assert!(SubtitleFormat::Srt.holds("dvb_teletext"));
        assert!(!SubtitleFormat::Ttml.holds("dvb_teletext"));
        assert!(!is_text("dvb_teletext"));
    }

    #[test]
    fn copies_a_teletext_stream_once_and_decodes_each_page_from_the_copy() {
        let mut french = track("dvb_teletext");
        french.index = 5;
        french.teletext_page = Some(889);
        let mut german = french.clone();
        german.teletext_page = Some(150);
        let copy = StreamCopy {
            index: 5,
            path: PathBuf::from("c.nut"),
        };
        let read = extraction_arguments(
            Path::new("f.ts"),
            &[target(track("subrip"), SubtitleFormat::WebVtt, "b")],
            std::slice::from_ref(&copy),
        )
        .join(" ");
        assert!(
            read.ends_with(concat!(
                "-n -i file:f.ts -map 0:3 -codec:0 webvtt -f webvtt file:b ",
                "-map 0:5 -codec:0 copy -f nut file:c.nut"
            )),
            "{read}"
        );
        assert!(!read.contains("-txt_"), "{read}");

        let pages = [
            (target(french, SubtitleFormat::Srt, "a"), copy.path.clone()),
            (
                target(german, SubtitleFormat::WebVtt, "g"),
                copy.path.clone(),
            ),
        ];
        let decoded = teletext_arguments(&pages).join(" ");
        // Decoder options before the input they apply to: an input per page.
        assert!(
            decoded.ends_with(concat!(
                "-copyts ",
                "-txt_format:0 text -txt_page:0 889 -fix_sub_duration:0 -i file:c.nut ",
                "-txt_format:0 text -txt_page:0 150 -fix_sub_duration:0 -i file:c.nut ",
                "-map 0:0 -codec:0 subrip -f srt file:a -map 1:0 -codec:0 webvtt -f webvtt file:g"
            )),
            "{decoded}"
        );
        // A track scanned before its pages were known: every subtitle page.
        let mut any = pages[0].clone();
        any.0.track.teletext_page = None;
        let decoded = teletext_arguments(&[any]).join(" ");
        assert!(
            decoded.contains("-txt_page:0 subtitle -fix_sub_duration:0 -i"),
            "{decoded}"
        );
    }

    #[test]
    fn drops_the_hls_timestamp_map_from_a_whole_webvtt_file() {
        // As Plex's build writes I Am Groot's French track.
        let written =
            b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:900000\n\n\n00:37.416 --> 00:38.625\nX\n";
        assert_eq!(
            without_timestamp_map(written.to_vec()),
            b"WEBVTT\n\n\n00:37.416 --> 00:38.625\nX\n"
        );
        // A cue's text is no header.
        let cue = b"WEBVTT\n\n00:01.000 --> 00:02.000\nX-TIMESTAMP-MAP=\n";
        assert_eq!(without_timestamp_map(cue.to_vec()), cue);
    }

    #[test]
    fn copies_a_track_already_in_the_format_asked() {
        let joined = extraction_arguments(
            Path::new("/m/film.mkv"),
            &[target(track("subrip"), SubtitleFormat::Srt, "/t/3.srt")],
            &[],
        )
        .join(" ");
        assert!(
            joined.ends_with("-i file:/m/film.mkv -map 0:3 -codec:0 copy -f srt file:/t/3.srt"),
            "{joined}"
        );
        let ass = extraction_arguments(
            Path::new("f"),
            &[target(track("ass"), SubtitleFormat::Ass, "a")],
            &[],
        )
        .join(" ");
        assert!(ass.contains("-codec:0 copy -f ass file:a"), "{ass}");
    }

    #[test]
    fn converts_tracks_into_other_formats_in_one_pass() {
        let mut ssa = track("ssa");
        ssa.index = 4;
        let joined = extraction_arguments(
            Path::new("f"),
            &[
                target(track("subrip"), SubtitleFormat::WebVtt, "a"),
                // SSA is not ASS to the muxer: it is converted.
                target(ssa, SubtitleFormat::Ass, "b"),
            ],
            &[],
        )
        .join(" ");
        assert!(
            joined.ends_with(
                "-i file:f -map 0:3 -codec:0 webvtt -f webvtt file:a -map 0:4 -codec:0 ass -f ass file:b"
            ),
            "{joined}"
        );
        let pgs = extraction_arguments(
            Path::new("f"),
            &[target(
                track("hdmv_pgs_subtitle"),
                SubtitleFormat::Ttml,
                "d",
            )],
            &[],
        )
        .join(" ");
        assert!(
            pgs.ends_with("-map 0:3 -codec:0 imsc_image -f imsc_image -embed_images 1 file:d"),
            "{pgs}"
        );
        let mov = extraction_arguments(
            Path::new("f"),
            &[target(track("mov_text"), SubtitleFormat::Srt, "c")],
            &[],
        )
        .join(" ");
        assert!(mov.contains("-codec:0 subrip -f srt file:c"), "{mov}");
    }
}
