# Media analysis and derived assets on the reference

What Plex Media Server 1.43.5.11029 computes from a media file once the scanner has
attached it to an item, how, where it keeps the result, and where that result belongs in our
schema. This document is the basis for the analysis half of an klapz scanner: a separate
binary that reads files and writes through the GraphQL API.

Every statement carries its source:

- **measured**: observed on the live reference (`127.0.0.1:32400`), in its logs, its database
  (opened read-only) or its files, or by running its binaries on the test libraries 27 and 28;
- **binary**: read from strings in `Plex Media Scanner.exe` / `Plex Media Server.exe` (help text,
  log formats, command templates, symbol names), not observed in action;
- **inferred**: a conclusion drawn from the above that no test settled.

Population figures come from the live database on 2026-11-17: 241,295 parts, 240,416 video,
379,889 audio and 321,490 subtitle tracks. Most of the real library's files sit on an
unreachable network mount, so every job the reference attempts on them today fails; what it
holds was computed when they were reachable.

## Overview

| Task | Runs in | Trigger | Writes | Our schema |
| --- | --- | --- | --- | --- |
| Media analysis | `Plex Media Scanner --analyze` (in-process libav) | new or changed file, `PUT …/analyze`, butler *UpgradeMediaAnalysis* | `media_items`, `media_parts`, `media_streams` columns and `ma:` keys; chapters (taggings type 9) | `media`, `media_part`, `media_stream`, `stream_dolby_vision`; chapters: `item_chapter`, `metadata_item.chapter_source` |
| Thumbnails / art from video | same process, after analysis | analysis without `--no-thumbs` | bundle `Thumbnails/thumbN.jpg`, `Art/artN.jpg`, `user_thumb_url` / `user_art_url` | no artwork kept |
| Deep analysis | `Plex Media Scanner --analyze-deeply` | butler *DeepMediaAnalysis* | per-track `bitrate`, `ma:requiredBandwidths`, `ma:deepAnalysisVersion`, `GoP-N.xml` | `media_stream.required_bandwidths`, `bitrate` |
| Video preview thumbnails (BIF) | PMS spawns `Plex Transcoder` | `PUT …/index`, after analysis (`GenerateBIFBehavior`), butler *GenerateMediaIndexFiles* | `Indexes/index-sd.bif`, `mi:indexes`, `mi:failureBIF*` | **none** |
| Chapter thumbnails | `Plex Media Scanner --generate --chapter-thumbs-only` | `PUT …/chapterThumbs`, butler *GenerateChapterThumbs* | `Chapters/chapterN.jpg`, `taggings.thumb_url` | **none** |
| Intro detection | PMS + `Plex Media Fingerprinter` (Chromaprint) | `PUT …/intro` on a season or show, butler *GenerateIntroMarkers* | blob type 5 per part, taggings type 12 `intro`, `pv:intros` | `item_marker` (imported, or detected: §6), `marker_detection` |
| Credits detection | `Plex Media Scanner` + `Plex Transcoder` + OpenCV EAST model | `PUT …/credits`, butler *GenerateCreditsMarkers* | taggings type 12 `credits`, `pv:credits`, `pv:creditsDetectionErrorCount` | `item_marker` (imported, or detected: §7), `marker_detection` |
| Loudness | `Plex Media Scanner --analyze-loudness` (libebur128) | butler *LoudnessAnalysis*, `PUT …/analyzeLoudness` | `ln:` keys on audio tracks | `stream_loudness` |
| Voice activity | PMS, Silero VAD (ONNX) | butler *GenerateVoiceActivity* (disabled here), `PUT …/voiceActivity` | `pv:voiceActivityDetectionVersion` | none, never ran |
| Ad (commercial) markers | `Plex Commercial Skipper` (comskip) | `PUT …/addetect`; DVR recordings only by default | taggings type 12 `commercial` | `item_marker` kind `commercial` |

## 1. Media analysis (`--analyze`)

### When it runs

**Measured.** `PUT /library/metadata/{id}/analyze` makes PMS spawn, with
`FFMPEG_EXTERNAL_LIBS` (the codec pack directory) and `X_PLEX_TOKEN` in the environment:

```
Plex Media Scanner.exe --analyze --manual --server-action index,chapterThumbs,intro,addetect --item 578173 --log-file-suffix " Analysis"
```

When it finishes, the scanner calls back PMS for each `--server-action`: `PUT …/addetect`,
`PUT …/index?force=0`, `PUT …/chapterThumbs?force=0&manual=1` and `PUT …/intro?force=0`. A
scan of new files runs `--analyze --item a,b,…` without `--manual`. During the run, the
scanner calls `/:/metadata/notify/changeItemState?…&mediaState=analyzing`, then `thumbnailing`,
then `idle`, so that clients can show progress, and calls `/library/changestamp` before every
save (**measured**).

Analysis on an already-analyzed file whose size and mtime are unchanged rewrote nothing
except `metadata_items.changed_at` (**measured**, item 578173).

**Here**, the same order, apart from the scan: a scan lists a file from its name, size and
time, and queues it (`media_task`); `core::scan::BackgroundAnalysis` then reads its headers —
this section's analysis — and queues what they call for: measuring its packets (§2), the deep
analysis the reference leaves to its butler, extracting its subtitle tracks and making its
thumbnails (§4). Each kind of task runs in a pool of its own, as many files at once as
`analysis.concurrency.*` says (2 for the headers, 1 for each other by default), a minute at
most for the headers and ten for the packets. A player does not wait for the
queue: `startStream` and `readMediaFile` read a file's headers at once when they are what it
waits for. An admin asks for work on a library or an item with `runMediaTasks` (Plex's
`…/analyze` and `…/index`): it is taken before the rest of its kind, whatever its setting. The queue is storage's, so a server that stops leaves it to the next.

`thumbOffset` and `artOffset` on `PUT …/analyze` become the scanner's `--thumbOffset` and
`--artOffset <percent>` (**binary**, help text). `--no-thumbs` skips image generation.

### How

**Measured.** The scanner opens the file **in process** with Plex's libav DLLs (`[MI] Opening
input file`, then `[FFMPEG] …` debug lines from `avformat_find_stream_info`). It reads only the
file's headers and the probe window: 2 ms for a 20-second file, 10 ms for a 1 GB episode.
It logs one summary line per part:

```
[MI]  * 26c23ba303ef7c749c5576d8617a445ab1ec2f07 [mkv h264/aac] Duration: 2467160ms, 1280x720 (1.777778) 25.000fps, bitrate=3208kbps, audio channels=2, optimizedForStreaming=0
```

The hex value is `media_parts.hash`. `[MI] Chapters had generic titles, clearing.` drops
every chapter title when each one is of the form *Chapter N* or a timestamp (**measured**: the
regexes `(?:chapter)?\.? ?(\d+)` and `[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}` in the binary,
matched whole; Jurassic World's `00:07:13.224`, mkvmerge's names for untitled chapters, are
cleared, Bikeriders' `Chapitre 01` kept). The binary also logs `[MI] Aborting chapter import
because there are more than %d chapters`; the limit was not found.

### What it writes, and what ffprobe gives for it

All measured on the three test files (two 720p H.264/AAC episodes and one 1080p H.264 film with
two E-AC-3 tracks and three SRT tracks), compared with `ffprobe -show_streams -show_format`
from the patched ffmpeg-plex 8.1.3 and the `trace_headers` bitstream filter.

**`media_items`** (our `media`):

| Reference | Value | ffprobe source |
| --- | --- | --- |
| `container` | `mkv` | `format_name` mapped (`matroska,webm` → `mkv`) |
| `duration` | ms | `format.duration` |
| `bitrate` | 7726375 (bps) | `format.bit_rate`, exact, before deep analysis |
| `width`, `height` | 1920×1080 | the first video track |
| `display_aspect_ratio` | 1.7777777910 (float32) | width / height × SAR |
| `frames_per_second` | 23.976024627685547 | `avg_frame_rate`, else `r_frame_rate`, as float32 (an MP4 whose 25 drifts is stored 25.011) |
| `video_codec`, `audio_codec`, `audio_channels` | `h264`, `eac3`, 6 | first video that is not a cover; the first of the audio tracks with the most channels, default or not (right on 112,304 of 112,304 media with several; the default track is wrong on 14,482) |
| `color_trc` | `bt709` | video `color_transfer` |
| `media_analysis_version` | 8 | the analysis' version (see below) |
| `extra_data` `ma:videoProfile`, `ma:audioProfile` | `high`, `lc` | track profiles, lower-cased |

**`media_parts`** (our `media_part`): `hash` (40 hex), `open_subtitle_hash`, `size`,
`duration`, `updated_at` (equals the file's mtime: 1620467892 for an episode whose mtime is
1620467892). `open_subtitle_hash` is the OpenSubtitles hash: file size plus the 64-bit
little-endian words of the first and last 64 KiB, which reproduces `84af7a8426a039b5` exactly.
`hash` matched none of SHA-1 over the first 64 KiB, the first MiB, the first and last 64 KiB,
or the path. Its definition, given by the repo owner: the SHA-1 of the size in decimal followed
by the hex SHA-1 of the first 64 KiB and, for a larger file, of the last 64 KiB; it reproduces
the published example (Big Buck Bunny, `782e3038c7290470c29320a840e5f92123912e56`), not yet a
part of the reference's library. ffmpeg-plex's ffprobe prints both as `format.hashes`
(`content`, `oshash`), and the scan stores them; `oshash` is absent under 128 KiB, as in
OpenSubtitles' reference implementation.
Part `extra_data`:

| Key | Count | Meaning |
| --- | --- | --- |
| `ma:container` | 240,381 | as on the media |
| `ma:videoProfile`, `ma:audioProfile` | 155,788 / 54,916 | as on the media |
| `ma:optimizedForStreaming` | 28,714 | MP4 `moov` before `mdat` |
| `ma:has64bitOffsets` | 8,558 | MP4 `co64` |
| `ma:hasThumbnail` | 10,051 | embedded cover art |
| `ma:packetLength` | 272 | MPEG-TS 188/192 |
| `ma:hasChapterTextStream` | 19 | chapters carried as a text track |
| `pv:chapters` | 157,199 | JSON `{"Chapters":{"Chapter":[{"name","start","end"}…]}}`, seconds as floats; `{"Chapters":{}}` without chapters (62,823 parts have some) |

Our `media_part` already carries `has_thumbnail`, `has_64bit_offsets`,
`optimized_for_streaming`, `packet_length`, `has_chapter_text_stream`, `content_hash`
and `open_subtitles_hash`.

**`media_streams`** (our `media_stream`): `codec` (`subrip` → `srt`), `index` (ffmpeg's
stream index, our `position`), `language` (ISO 639-2 → 639-1: `fre` → `fr`; a value that is
not a tag, teletext's `fra,fra`, is stored `und`, a word such as `unknown` as it is — ours stores
every value as the canonical tag of `core::language::LanguageTag`, region kept (`fr-CA`), and
a word naming no language as none, what the file wrote staying in `declared_language`; Matroska's
implicit English needs nothing, since ffprobe reports `eng` for a track without the element and
nothing for one written `und`, which the reference leaves without), `channels`, `bitrate`,
`default`, `forced`. A cover picture stored as a video track (`attached_pic`) has no row: the
part's `ma:hasThumbnail` stands for it. Video `extra_data`, every value a string:

| Key | Test value | ffprobe source | Reproduced |
| --- | --- | --- | --- |
| `ma:profile` | `high` | `profile` lower-cased | yes |
| `ma:level` | `40`, `31` | `level` | yes |
| `ma:width`, `ma:height` | 1920, 1080 | `width`, `height` | yes |
| `ma:codedWidth`, `ma:codedHeight` | 1920, **1088** | SPS `(pic_height_in_map_units_minus1+1)×16`; ffprobe's `coded_height` says 1080 | via `trace_headers` |
| `ma:refFrames` | 4, 2 | SPS `max_num_ref_frames`; ffprobe's `refs` says 1 | via `trace_headers` |
| `ma:hasScalingMatrix` | 0 | SPS `seq_scaling_matrix_present_flag` | via `trace_headers` |
| `ma:bitDepth` | 8 | `bits_per_raw_sample`, which ffprobe gives for H.264 only; else the pixel format's (`yuv420p10le` 10) | yes |
| `ma:chromaSubsampling` | `4:2:0` | from `pix_fmt` | yes |
| `ma:chromaLocation`, `ma:colorRange`, `ma:colorSpace`, `ma:colorPrimaries`, `ma:colorTrc` | `left`, `tv`, `bt709`… | same names | yes |
| `ma:frameRate` | `23.976`, `25.011` | `avg_frame_rate`, else `r_frame_rate`, three decimals | yes |
| `ma:scanType` | `progressive` | `field_order` | yes |
| `ma:requiredBandwidths` | eight values | deep analysis (§2) | no |

Measured on 38 sample files chosen to cover every container, codec and layout of the library
(2026-11-19), and checked against the whole library where it says:

- `ma:pixelAspectRatio` is written for any non-square ratio, `ma:anamorphic` 1 only past 5 %
  off square: 967:960 is stored with `anamorphic` 0, and no ratio of the library lies between
  4.9 % and 5.2 %.
- A Matroska crop (`PixelCrop*`) was not applied by the reference's libav: Fleabag, 1920×1080
  shown as 1920×800, is 27:20 and 2.35 there. ffprobe 8.1 applies it and says 1:1, and reports
  the crop as *Frame Cropping* side data, from which the reference's ratio is rebuilt.
- `ma:codecID` is the codec tag of MPEG-4 Part 2 (`XVID`, `DX50`, `DIVX`, `mp4v`) and HEVC
  (`hev1`, `hvc1`) in any container, and of no other codec: not H.264's `H264` nor MS-MPEG4's
  `DIV3`, even in an AVI.
- `ma:profile`: `dts-hd ma + dts:x` is `ma + dts:x`, MPEG-4's `advanced simple profile` is
  `advanced simple`, and PCM's is its sample format, `pcm_s16le`.
- MPEG-2's coded size is its picture size (720×576), which ffprobe states only after decoding.
- `ma:hasChapterTextStream`: an MP4 with a data track tagged `text`.
- `ma:streamIdentifier` is the container's number for the track, ffprobe's `id`: an MP4 track
  ID, an MPEG-TS PID (`0x44` is 68). An AVI's is its index, which ffprobe 8.1 no longer
  reports, and 0 is never stored (6,230 first AVI tracks without one, 6,606 later ones with
  their index); Matroska has none. MP4s without one are those never analyzed (version 0).

`tools/capture_scan_samples.py` keeps each sample's ffprobe output, H.264 trace, layout and the
reference's stored rows under `crates/scanner/tests/fixtures/samples`; `crates/db/tests/
scan_samples.rs` replays them through the parser and the scan's storage and compares every
column and `ma:` key with the reference's, its few known differences listed with their reason.
- The Plex surface adds `timeStamp="1"` to a part of 192-byte packets.

Other video keys in the library: `ma:title` (30,935), `ma:streamIdentifier` (8,846),
`ma:pixelAspectRatio` + `ma:anamorphic` (7,856), `ma:codecID` (6,368, the FourCC),
`ma:original` / `ma:dub`, `ma:closedCaptions` (1,182), `ma:headerCompression`,
`ma:separateFields`, `ma:HDR10PlusPresent` (173) and the eight `ma:DOVI*` keys (2,651:
`DOVIPresent`, `DOVIVersion`, `DOVIProfile`, `DOVILevel`, `DOVIBLCompatID`, `DOVIBLPresent`,
`DOVIELPresent`, `DOVIRPUPresent`). ffprobe exposes the last two groups as `side_data_list`
entries (*DOVI configuration record*, HDR10+ via frame side data, which requires reading frames,
not only headers: **inferred**).

Audio: `ma:samplingRate`, `ma:audioChannelLayout` (`5.1(side)`, `stereo`: ffprobe's
`channel_layout` verbatim), `ma:profile` (`lc`, `dolby digital plus + dolby atmos`: ffprobe's
`profile` lower-cased), `ma:bitDepth` (lossless only), `ma:title`, `ma:visualImpaired`,
`ma:hearingImpaired`, `ma:comment`. Subtitles: `ma:title`, `ma:format` (sidecars),
`ma:embeddedInVideo` (EIA-608 in the video), `ma:hearingImpaired`. All of these already have
typed columns in `media_stream` and `stream_dolby_vision`.

**Conclusion (measured):** ffprobe from ffmpeg-plex, plus `trace_headers` for three SPS fields,
reproduces every per-track value of the normal analysis on the test files. The SPS figures are
H.264's alone: over the reference's library, every video track of another codec (HEVC, AV1,
MPEG-4, MPEG-2, VC-1, VP9…, 39,297 tracks) stores `ma:refFrames` 1, no `ma:hasScalingMatrix`,
and a coded size equal to its size or rounded up to 8, 16 or 32 (HEVC: 1036 → 1040), which is
ffprobe's `coded_width` and `coded_height` for those decoders (**measured** on HEVC, AV1, VP9,
VC-1 and MPEG-4 samples). ffprobe 8.1 no longer prints `refs` at all. A tag `BPS` gives a
subtitle its rate (Bull: 77); `BPS-eng`, which an older mkvmerge wrote on Soul, is not read,
and Soul's subtitles had no rate before their deep analysis (**measured**). An audio track
without a language tag is stored without one; ours takes the French dub the file's name gives
when it is the file's only audio track, a deliberate divergence (`.claude/rules/scan.md`). Two `media_items`
values differ by origin: `bitrate` is the container's, and the video track's `bitrate` is
`format.bit_rate` minus the audio tracks' declared bitrates (Soul: 7726375 − 256000 − 768000
= 6702375, stored exactly), even beside a `BPS` tag (Terra Firma: 4533 left, 4531 tagged); a
file with two video tracks gives each its tag instead (Steven Universe). Bull's video track stored the format bitrate itself (3208969),
because its AAC track declares no bitrate in the header (**inferred**).

### Versions

`media_items.media_analysis_version`: 8 on 17,129 items, 7 on 134,070, 6 on 5,991 and 0 on 84,091
(never analyzed: files unreachable when added) (**measured**). The butler's
*UpgradeMediaAnalysis* re-analyzes anything below the current version (**binary**: task name;
the version comparison was not observed).

### Chapters

**Measured.** Chapters are stored twice: in the part's `pv:chapters` JSON (seconds) and as
taggings of **tag type 9** on the item, one per chapter, `index` from 1, `time_offset` /
`end_time_offset` in ms, the tag's `tag` being the chapter title — one tag per title, shared by
every chapter that bears it, the empty one included — and `thumb_url`
`/library/media/{media_id}/chapterImages/{index}` when a thumbnail exists (418,442 of 519,141
rows on 64,251 items; on 81 items with several versions the image is drawn from another than
the first in 80). The item's `ma:chapterSource` says where they came from: `media` (62,253),
`agent` (699, whole seconds, from Plex's metadata) or `mixed` (627).

A time is the chapter's timestamp times its time base in floating point, kept to **six
significant digits**, then in milliseconds: 1462.544417 s is 1462540, 247.830917 s 247831,
433.224 s 433224, and 1037.745 s, a hair above in floating point, 1037750 (**measured**: 86 of 86
chapters of the 38 sample files). The ten-millisecond rounding it looks like above 1000 s is the
sixth digit.

A chapter has **one title and no language**. A Matroska chapter can carry a `ChapterDisplay`
per language; libavformat keeps the `ChapString` of the last one it reads and skips
`ChapLanguage` (`matroska_chapter_display`, `EBML_NONE`; each string read replaces the one
before). **Measured** on three files written by mkvmerge, displays `fre, eng`, `eng, fre` and
`fre, eng, ger`: `Plex Transcoder.exe`, whose `avformat-60.dll` the scanner loads too,
ffmpeg-plex's `-probe` and a stock ffprobe all give `Part`, `Partie` and `Teil`, whatever the
library's or the client's language. The scan through the reference server itself was not run
(it was stopped).

`GET /library/metadata/{id}?includeChapters=1` publishes `<Chapter id="{tag id}"
filter="thumb={tag id}" tag=… index=… startTimeOffset=… endTimeOffset=… thumb=…/>` after the
tags, `tag` absent for an untitled chapter and `thumb` without an image; `includeChapters` with
any other value, and every listing, publish none. `chapterSource` is on the item everywhere,
listings included, among the packed attributes in name order (**measured**).

**Ours.** `item_chapter` holds one row per chapter (item, position, start and end, title, the
version its image was drawn from) and `metadata_item.chapter_source` the origin. The importer
copies the taggings; a scan stores the chapters of the file that describes the item — its first
version's first, as for its duration — with `media`, and rewrites them when that file changes.
A stacked version's other files contribute none. The scanner applies both rules above, and the
replay of the 38 samples compares every chapter with the reference's.

Beyond the reference, the repo owner's decision: ffmpeg-plex also prints each display's string
as `title-{language}` (ChapLanguageBCP47 when the display states one, else ChapLanguage,
English when it states neither, `und` none), and the scan stores them in
`item_chapter_title`, one row per chapter and language, the language as a track's (`fr`,
`en-GB`). A language whose every title only numbers its chapters is left out, as `title` is
cleared. `title` stays the reference's reading.

## 2. Deep analysis (`--analyze-deeply`)

**Measured** on episode 578173 (`--analyze-deeply --force --item 578173`; without `--force` it
did nothing, the part being at `ma:deepAnalysisVersion` 6):

- It **demuxes every packet without decoding**: 170,000 packets of a 41-minute 1 GB file in
  0.3 s (`Deep Analysis: Read N packets at T`), then sorts them and runs a *file bitrate
  analysis* and a *stream bitrate analysis* per track.
- It sets each track's `bitrate` to the measured average: video 3208969 → **3110461**
  (Matroska's `BPS` tag says 3110461, identical), subtitle 77 → 76, audio unchanged at 96000.
  The media's `bitrate` became 3206539.
- It writes `ma:requiredBandwidths` on the part and on every track: eight kilobit values, one
  per buffer size from the smallest (for 1-kbps subtitles, `1,1,1,1,1,1,1,1`; values of
  2147483647 occur for a buffer no bandwidth fills). The forced run recomputed the same values.
- It saves `GoP-{stream index}.xml` in the part's bundle (`Contents/GoP-0.xml`), one `<Group
  pts=… duration=… size=…/>` per GoP in ms and bytes under `<VideoStream timebaseNumerator="1"
  timebaseDenomenator="1000">` (the misspelling is Plex's). The forced run rewrote it
  byte-identical.
- `pv:deepAnalysisDate` is **not** the date of the analysis: it equals the file's mtime on all
  three test files (1620467892, 1620468101, 1610180026) and did not move with the forced run.
- `ma:deepAnalysisVersion` is `6` on all 156,677 deeply analyzed parts.

The transcoder decides whether to copy the video by comparing a client's bandwidth with
`requiredBandwidths` (`docs/plex/spec-gaps.md`, *Quality follows a fixed ladder*; **binary**:
*Cannot direct play this item. Required bandwidth is not known and only {2}kbps is available.*).

**The measured rates (reproduced on the test files and the five samples in that state).** Each track's rate, and the
media's, is its packets' bytes × 8 divided by the time **all** the packets span — the earliest
start (presentation time, else decoding time) to the latest end (start plus duration) — and
truncated. The span replaces the duration too: Soul's packets end at 6031.567 s, its header says
6031.568, and its forced deep analysis rewrote the media's and the part's `duration` to 6031567.
A track measured at 0 (Soul's forced subtitles: ten packets, 318 bytes) stores no rate. Every
value the reference stored then matches ours: Soul 7723977, audio 255977 and 767936, subtitles
none, 69 and 80, video 6699911; Bull E01 3206539, 3110461, 96000, 76; E02 3218631, 3122539,
96000, 91. Dividing by the container's duration instead puts Soul's video one unit off.

Soul's state before (`ma:deepAnalysisVersion` 6, yet the declared rates) was a normal analysis
rewriting the tracks after the deep one, which the version then kept from running again
(**inferred** from the tracks' `updated_at`, later than the deep analysis).

**That state is the common one.** Of 38 sample files, all at `ma:deepAnalysisVersion` 6, the
reference publishes the declared rates for 33 and the measured ones for 5, and over the library
97 Opus tracks have a rate where 102 have none, which only a deep analysis gives them
(**measured**, 2026-11-19). What a file shows thus depends on the order its analyses ran in,
not on the file. Scanned twice, with and without `--deep`, every rate and duration of 34 of the
38 is the reference's in the mode it is in; the rest are two MPEG-TS files whose AAC rates the
reference's older libav estimated differently (80 where ffprobe 8.1 declares 73), an E-AC-3
Atmos track it stored at 320 kb/s against a declared and tagged 768, and 1 ms of duration.

**We keep the measured rates**, the repo owner's decision (2026-11-20): a scan stores what the
deep analysis measured, the reference's state when its analyses ran in the right order, rather
than copying the declared rates most of its files show. A measured rate is the one a transcode
decision should rest on; the headers alone serve only when the deep analysis cannot finish.

**Not reproduced.** The buffer sizes behind the eight `requiredBandwidths` values were not found. On Soul, video
stored `10639,9885,9182,9033,9033,9033,9033,9033` against an average of 6700 kbps; neither a
startup-delay model (`max_t S(t)/(t+d)`), nor sliding windows, nor a leaky bucket of fixed size
(`max_t (S(t)−B)/t`) gives a sequence that levels off at 9033 for the five largest buffers. Our
tools do have everything needed (`ffprobe -show_entries packet=stream_index,pts_time,size`
dumps Soul's 525,138 packets in 7 s), so this remains a question of finding the rule; see the
open questions.

## 3. Thumbnails and art taken from the video

**Measured** (analysis log): for an item without artwork, the analysis grabs three frames at
**25 %, 50 % and 75 %** of the duration, decodes each in process and writes
`Contents/Thumbnails/thumb1.jpg` … `thumb3.jpg`, fitted inside 720×512 (720×405 for 16:9). For
a film it also writes `Contents/Art/art1.jpg` … `art3.jpg` at 1280×720: the art and thumbnail
of the same number are the same frame (identical PSNR against any reference frame). The film's
frames did not match exact or key-frame seeks at 25/50/75 % (PSNR 12–26 dB), so the film's
offsets are not settled: `--thumbOffset` / `--artOffset` exist for that purpose.

The bundle is the part's: `Media/localhost/{hash[0]}/{hash[1:]}.bundle/Contents/…`, referenced
from `metadata_items.user_thumb_url` / `user_art_url` as `media://{hash[0]}/{hash[1:]}.bundle/
Contents/Thumbnails/thumb3.jpg`. On all three test items the chosen image was the **smallest
JPEG** of the three (thumb3 of 24014/21697/14858 bytes, thumb1 of 17930/19243/18373, art3 of
61669/76534/28864): a coincidence on three cases, not a rule.

The blur hashes and UltraBlur corner colors (`pv:thumbBlurHash`, `pv:artBlurHash`,
`pv:ultraBlur*`) are computed from the chosen image afterwards, by PMS (already in
`item_corner_colors`; `transcoder::backdrop` reproduces the algorithm).

Our server keeps no artwork today; an klapz scanner would produce these with ffmpeg-plex
(`-ss`, one frame, scaled) and needs somewhere to store images.

## 4. Video preview thumbnails (BIF)

### Generation

**Measured.** `PUT /library/metadata/{id}/index?force=1` schedules a *BaseIndexFrameFile* job in
PMS (`building index (320x240) for parts…`), which **skips silently while the file
`index-sd.bif` exists**, even with `force=1`. With the file removed, PMS spawned:

```
"Plex Transcoder.exe" -codec:v h264 -skip_frame:v nokey -i <file> -threads 0 -nostats -q 3 -loglevel quiet
  -filter_complex "[0:V:0] fps=fps=0.500000:round=up,scale=w=320:h=240:force_original_aspect_ratio=decrease [out]"
  -map [out] "<bundle>\Contents\Indexes\tmp\img-%06d.jpg"
  -progressurl http://127.0.0.1:32400/video/:/transcode/session/bif/<activity uuid>/progress
```

with the working directory `Contents/Indexes`. It took 6 s for a 41-minute 720p episode, and the
result was **byte-identical** to the BIF made on 2026-11-11. `-skip_frame:v nokey` follows
`GenerateBIFKeyframesOnly=1`, `fps=0.5` follows `GenerateBIFFrameInterval=2`, and
`-codec:v` names the source codec. PMS then packs the JPEGs into the BIF and deletes `tmp`
(**inferred**: the pack step is not logged). The job registers an activity *Generating video
preview thumbnails*.

Preferences (**measured**, `/:/prefs`): `GenerateBIFBehavior` (`never` | `scheduled` | `asap`, here
`asap`), `GenerateBIFFrameInterval` 2, `GenerateBIFKeyframesOnly` 1,
`GenerateIndexFilesDuringAnalysis` 0, `ButlerTaskGenerateMediaIndexFiles` 0, and per library
`enableBIFGeneration`.

### Format

**Measured** on three BIFs. Roku's BIF:

| Offset | Content |
| --- | --- |
| 0 | magic `89 42 49 46 0D 0A 1A 0A` |
| 8 | version, u32 LE: 0 |
| 12 | image count, u32 LE: 1234 for 2467 s, 3016 for 6031 s (`ceil(duration / 2 s)`) |
| 16 | frame-wise separation, u32 LE: **0**, which per Roku means 1000 ms |
| 20–63 | zero |
| 64 | index: `count + 1` pairs of u32 LE (timestamp, byte offset); the timestamp is in seconds (0, 2, 4…), the last pair `(0xFFFFFFFF, file length)` |
| … | the JPEGs, back to back: 320×180 for 16:9 sources (`yuvj420p`) |

### Serving

**Measured** on part 5571720:

- `GET /library/parts/{part}/indexes/sd` answers the file as stored, `application/octet-stream`.
  `?interval=ms` rebuilds a BIF with timestamps every `interval/1000` s, each picking the
  stored frame nearest the time, ties upward (3 s: 3 → frame at 4, 9 → 10; 5 s: 5 → 6, 15 →
  16), count `ceil(last timestamp / interval)`, without a `Content-Type`.
  `interval=1000` answered the stored file.
- `GET /library/parts/{part}/indexes/sd/{offset ms}` answers one JPEG (`image/jpeg`), frame
  `floor(offset / 2000)`: 3999 → the frame at 2 s, 5000 → 4 s. **The last frame is never
  served**: offsets from 2,464,000 to 9,999,999 all answer the frame at 2464 s, not the one at
  2466 s that the file holds.
- `hd` is `404`, as is an unknown part.

Part `extra_data` records the state: `mi:indexes` = `sd` (783 parts), or on failure
`mi:failureBIF` = the codec pack's version (`a336ba9-16a9aaf440ee9a92b75f070b`),
`mi:failureBIFResultCode` (3) and `mi:failureBIFRetryCount` (156,665 parts, all from the
unreachable mount). PMS skips a part *previously failed … with the same FFMPEG version*
(**measured**, log). The Plex surface publishes them as `Part` attributes `indexes="sd"`,
`failureBIF`, `failureBIFResultCode`, `failureBIFRetryCount` (**measured**, item 28132).

**Reproducible:** completely with ffmpeg-plex (same command, our own packer). **Done:** the
analysis queue makes it after a file's headers wherever `analysis.preview_thumbnails` is on,
the server's setting or its library's (`GenerateBIFBehavior` and `enableBIFGeneration` in one),
and keeps it on disk by the file's content hash, not by part
(`KLAPZ_EXTRACTS_DIR/{hash[..2]}/{hash}/index-sd.bif`): like the reference skipping a part whose
`index-sd.bif` exists, a content found there is not made again, and every copy of the file
shares it. No failure state is kept: a file whose video ffmpeg cannot decode is not tried again
until it changes or a forced scan queues it. Serving it (`/library/parts/{part}/indexes/sd`) is
still to come.

## 5. Chapter thumbnails

**Measured**: `PUT …/chapterThumbs?force=0&manual=1` makes PMS spawn `Plex Media Scanner.exe
--generate --chapter-thumbs-only --item N --force` (activity *Generating video chapter
thumbnails*); for a file without chapters it logs `Generated new chapter thumbnails` and
writes nothing. None of the reference's files are reachable, so no chapter image exists on
disk (0 files under `Chapters/`).

**Binary**: images are `Contents/Chapters/chapter%d.jpg`, logged as `Created chapter thumbnail
for metadata item %d, media item %d for chapter number %zu:%d at %s`, refused above a limit
(`Chapter count exceeds thumnail limit of %d`), served at `/library/media/%d/chapterImages/%d`
(the `thumb_url` stored on the chapter's tagging). Part keys `chapterImageSeekFailure`,
`chapterImagesStale` record failures. `GenerateChapterThumbBehavior` (`asap` here) and the
butler's *GenerateChapterThumbs* drive it. The frame's position within the chapter, its size
and the limit were not measured.

## 6. Intro detection

**Binary.** Intro detection runs in PMS (`IntroDetector`) on a **season** or a show, never on
one episode: `PUT /library/metadata/{episode}/intro` answers `404` (**measured**), and
`IntroDetector: Unable to run intro detection for item %d (missing item, or unexpected type)`
exists. Its steps, from the binary's log strings:

1. *Intro Detection Flac*: each episode's audio is transcoded to FLAC.
2. `Plex Media Fingerprinter.exe -length N <flac>`: the Fingerprinter **is** Chromaprint's
   `fpcalc` 1.5.1 (**measured**: `-version` prints `fpcalc version 1.5.1 (FFmpeg Lavc60.31.102…)`,
   same options, default algorithm 2).
3. The fingerprint is stored in the blobs database, then episodes are compared pairwise.
4. `IntroDetector: Less than half of episodes have an intro. Clearing intros for [%d]`: an
   intro is kept only when at least half the season shares it.

**Blob type 5 (measured)**, `linked_type='media_part'`, `linked_id` = part id, 131,863 rows, one
per part: gzip of comma-separated **unsigned 32-bit Chromaprint raw values**. Running the
Fingerprinter with `-raw -length 1234` on a FLAC of Bull E01's first 1234 s gave 9945 values
in the same textual form (≈ 8.075 per second, one per 4096/3 samples at 11,025 Hz = 123.83 ms).
On 120 sampled blobs, the fingerprint covers **the first half of the episode** (values ×
0.12383 s ÷ duration = 0.499 median), and **600 s** for shorter ones (a constant 4825 values on
11- and 14-minute episodes; whole episodes under 10 minutes give a ratio of 0.99). So `-length
= max(duration / 2, 600)`, capped at the duration (**inferred** from the measurement).
Consecutive episodes of one series share their first values (`3252763646,3287431470,…`).

**Markers (measured)**: taggings of tag type 12 (one tag, id 189893 for credits on item 28132),
`text='intro'`, `time_offset` / `end_time_offset` in ms, `extra_data` `pv:version=5`: 80,228
rows, all on episodes, at most one per episode (80,207 episodes). Intro starts are multiples of
the Chromaprint step: 990 ms (11,895 intros), 1114, 1238, 1361, 1485… = k × 123.83 ms with **k
≥ 8**; the first eight values are never used. The part's `pv:intros` repeats them as
`{"MediaPartMarkersArray":{"attributeName":"intros","version":5,"MediaPartMarker":[{"startTimeOffset":990,"endTimeOffset":25345}]}}`;
`""` (10,514 parts) means detected with no intro. The spec's `threshold` parameter on
`PUT …/intro` feeds the comparison; its default and the matching algorithm were not found.

Enabling: library setting `enableIntroMarkerGeneration`, which libraries using the `none` agent
(both test libraries) do not have, and server setting `GenerateIntroMarkerBehavior` (absent from
`/:/prefs` here). The test season could therefore not be run, and **no intro run was observed**.

**Reproducible:** the fingerprints, exactly, with ffmpeg-plex (FLAC) and `fpcalc` 1.5.1 or the
Chromaprint library (algorithm 2, raw). `item_marker` (kind `intro`, `version`) holds the
imported results; fingerprints have no place in our schema and are not kept beyond a season's
comparison.

**Here** (`core::detection`). The comparison was designed against the reference's own input
and output: `tools/dump_intro_fingerprints.py` draws seasons with their stored fingerprints and
intros, and `crates/core/examples/intro_replay.rs` runs ours over them.

1. Each episode's first audio track is fingerprinted by ffmpeg-plex (`klapz_scanner::fingerprint`)
   over the reference's length, half the episode, ten minutes at least.
2. Each pair of a season's episodes is aligned on the shifts at which most values agree
   exactly (the 20 likeliest, four agreeing values at least); at a shift, two values are the
   same sound when at most **6 of their 32 bits** differ, and a shared span is a run of such
   values with no gap over **3.5 s**, 15 s to 150 s long. The pair keeps its longest.
3. An episode keeps the span that agrees, both edges within 5 s, with the most others found in
   it, if a **third** of its peers found it, its earliest edges taken; its start is never before
   the eighth value (990 ms), as on the reference.
4. Less than half the season with an intro clears them all, the reference's rule.

Measured over two draws of 60 seasons of the reference library (791 and 802 episodes):

| Draw | Reference's intros found | Missed | Found where the reference has none | Start, median error | End, median error |
| --- | --: | --: | --: | --: | --: |
| seed 7 | 454 of 455 | 1 | 18 | 0.76 s | 1.04 s |
| seed 11 | 377 of 381 | 4 | 12 | 1.15 s | 1.21 s |

Every one of those seasons had been looked at by the reference (`pv:intros` on every part), so a
season without its intros is one it decided has none. Tolerating 4 bits finds as many with fewer
extras in seasons without an intro, but starts 1.5 s late; 8 or 10 bits find more the reference
does not have.

## 7. Credits detection

**Binary.** Credits detection runs in `Plex Media Scanner` (`CreditsDetector`,
`--creditsTempDataPath`, log suffix *Credits*), in a temporary directory `PlexCreditsDetection-…`:

1. `Plex Transcoder.exe -codec:v … -skip_frame … -threads …` extracts frames with
   `[in]fps=0.5,scale=w=320:h=320:force_original_aspect_ratio=increase,showinfo[out]` into
   `thumb-%05d.jpeg`, with `ffmpeg.log` parsed for `Parsed_showinfo` `n`, `pts`, `pts_time`.
   Whether the whole film or only its end is extracted was not found.
2. Each frame goes through `model_v1.pb`, downloaded from
   `https://s3.amazonaws.com/files.plexapp.com/storage_ml/credits-detection/model_v1.pb`
   (*Model hasn't been downloaded*, *Could not download model file*) and run with OpenCV
   4.5.5's `dnn` (`readNet`, `blobFromImage`, `forward`). Its output layer
   `feature_fusion/Conv_7/Sigmoid` is the score map of **EAST**, the scene-text detector: the
   model finds text, it does not recognize credits.
3. Per frame it writes a row to `thumbnail_data.csv`: `index, pts, ptsTimeMs, log, entropy,
   histogramPeakRatio, numTextDetections, textXCenter, textYCenter`, then a decision to
   `result.json`: `status, hasCredits, timestamps, indices, version, errorReason`.

`onnxruntime.dll` and `Music.tflite` (TensorFlow Lite, the *Music Analysis* task's sonic model)
are not part of credits detection.

**Measured**, the stored results: taggings type 12 `text='credits'`, `pv:version=4`; 137,635
rows: 116,922 on 113,435 episodes and 20,713 on 17,815 films (of 18,333). `pv:final=1` marks the
credits that run to the end (124,636 rows); a film or episode can have several credits markers,
the final one last. Part keys: `pv:credits`
(`{"MediaPartMarkersArray":{"attributeName":"credits","version":4,"MediaPartMarker":[{"startTimeOffset":1333808,"endTimeOffset":1433120,"final":true}]}}`,
an array without `MediaPartMarker` when none was found) and `pv:creditsDetectionErrorCount` (1 to
4; at 4 *has failed too many times, we will not retry again*). Credits on films start at 79 %
of the duration at the earliest (credits markers without `final`) and 82 % (final ones).

Settings: `GenerateCreditsMarkerBehavior` with an online option: *Credits markers can be
generated locally and/or retrieved via an online database … if this preference is set to
'both' then any locally detected markers are submitted anonymously back* (**binary**). The
library setting `enableCreditsMarkerGeneration` is absent from the test libraries: `PUT
…/credits?force=1&manual=1` answered `403` (**measured**), and no credits run was observed.

**Reproducible:** frame extraction and EAST (OpenCV `dnn`, or ONNX after conversion) are
available, but the decision rule from the CSV features to a start time is unknown, and
klapz keeps decoding out of process (EAST would run in a child of the server on JPEGs, which
the image rule allows only if the owner extends it). Results go to `item_marker` (`credits`,
`is_final`, `version`).

**Here** (`core::detection::credits`), without a model: the frames are sampled as the reference
samples them, one every two seconds from key frames alone (`-skip_frame nokey`, `fps=0.5`), from
75 % of the file to its end, scaled to 320 pixels and measured by ffmpeg's `signalstats`
(`klapz_scanner::frame_signals`). A frame shows names when its darkest tenth is black (`YLOW`
≤ 17), nine tenths of it dark (`YHIGH` ≤ 100), its colour faint (`SATAVG` ≤ 4) and some pixel
bright (`YMAX` ≥ 150): white text on black. A run of such frames, one frame of another kind
tolerated, black frames neutral, shorter than 15 s left out, and runs 10 s apart joined, is
credits when it lasts 30 s, or 15 s when it ends the file; ending within 10 s of the end it runs
to it and is final. An episode's ending (its last quarter, ten minutes at most) is also
fingerprinted and compared with its season's as intros are, 15 s to 10 minutes shared; what its
season shares joins what its frames show.

Measured on the reference's own files, which its library holds as other releases:

| File | Reference | Here |
| --- | --- | --- |
| *Soul*, WEB 1080p (6,032 s) | 5,428–5,976 s on the BluRay; 5,418–5,980 s, then a final 6,012 s on to the end, on the 4K WEB | 5,418–5,978 s, and the 34 s of title cards (5,360–5,394 s) before the last scene |
| *Bull* S05E01 (2,467 s) | 2,545 s to the end, final, on a release 116 s longer | 2,442 s to the end, final |
| *Bull* S05E02 | 2,542 s to the end, final, on that release | 2,446 s to the end, final |

A dark, colourless scene with no pure black (*Bull* S05E02 at 2,118 s: `YLOW` 23) is no credits.
Credits drawn over the picture, or in colour, are not found from the frames; an episode's are
when its season's endings share their sound.

Detection reads a season of 40-minute episodes in about 5 s per episode and the last quarter of
a 1080p film in about 8 s, on a local disk.

### From chapters (ours)

**Binary.** The reference does not read chapter titles for its markers: no string of its
server or scanner ties a chapter to an intro or credits.

**Ours.** A chapter whose title names an intro or credits is taken as it is, before anything is
read (`detection::chapters`): a file whose chapters answer every kind it awaits is not opened,
and an episode whose chapters answer is still compared with its season for the others. Titles
are read as words in any language — folded, split at punctuation, at a lower-case letter
followed by an upper-case one and between letters and digits, a leading `4.` or `Chapter 5` and
a trailing number dropped — and the rest must be a name whole: `Intro`, `Opening`, `OP`,
`Title Sequence`, `Générique de début`, `Vorspann`, `Sigla iniziale`, `オープニング` for an
intro; `End Credits`, `Ending`, `ED`, `Outro`, `Générique de fin`, `Abspann`, `Titoli di coda`,
`Créditos finales`, `エンディング` for credits; `Credits` and `Générique` for either, by where
they sit. A title marking a point (`Intro Start`, `OpenCreditStart`, `GénériqueFin (In)`)
names the chapter it opens; one marking an end (`Intro End`, `Credits End`, `GénériqueFin
(Out)`) names what follows, nothing. A title of several parts (`Opening Credits, Title
Sequence`, `Générique (fin) - Ending`) names something when every part names the same;
`Epilogue/End credits`, `Post-credits scene` and `Introduction to the case` name nothing. An
intro sits in the first half and lasts 5 s to 5 minutes, credits in the second half and last
10 s; chapters naming the same thing back to back are one, and credits ending within 10 s of
the end run to it and are final.

The names were drawn from the 47,294 distinct chapter titles of the reference library, whose
most common are `Credits` (14,712 chapters), `Intro` (12,004), `End Credits` (9,108),
`Opening`, `Ending`, `Title Sequence`, `Générique de fin` and `Générique de début`. Measured on
the 41,773 films and episodes with named chapters and a marker of the reference
(`tools/dump_chapter_markers.py`, `examples/chapter_replay.rs`):

| | Both | Chapters only | Reference only | Start apart, median | Within 10 s |
| --- | --- | --- | --- | --- | --- |
| Intros (episodes) | 14,024 | 4,115 | 7,884 | 2.8 s | 82 % |
| Credits | 26,181 | 1,319 | 12,156 | 2.0 s | 80 % |

Where the reference alone has one, the chapters name none and the sound and frames are read as
before. Where the chapters alone do, most are `Intro` and `Title Sequence` chapters of seasons
the reference found no shared intro in.

## 8. Loudness

**Binary.** `--analyze-loudness` (`LoudnessScannerGroup`), libebur128 (`EBUR128_DUAL_MONO only
works with mono files!`), log lines `Loudness: Track loudness %.2f gain %.2f dB, peak %.6f,
range: %.2f` and `Album loudness … min track gain …`, `Saved %zu loudness points in %zu bytes`
(the per-100 ms curve behind `/library/streams/{id}/levels` and `/loudness`), loudness ramps
(`includeLoudnessRamps`, *Start ramp*, *End ramp*) for smart transitions, and
`LoudnessReplayGainStyle`. Settings: `LoudnessAnalysisBehavior` (`asap` here),
`LoudnessAnalysisThreads`, library `enableLoudnessAnalysis`. It is a music feature: *loudness
leveling and smart transitions*.

**Measured.** 89 audio tracks carry `ln:` keys, all on films, from an older run:
`ln:loudness` (integrated, LUFS), `ln:lra` (LU), `ln:peak` (true peak; 0.08, 1.47), `ln:threshold`,
`ln:gainOffset`, `ln:loudnessAnalysisVersion` `0.02`, two decimals each; already imported into
`stream_loudness`. `GET /library/streams/{id}/levels` and `/loudness` answer `404` even for those
89 tracks, so no curve is stored for them. `--analyze-loudness --force --item 578173` on an
episode exited at once and changed nothing, and `PUT …/analyzeLoudness` answered `403` on the test
film. Without a music library, no loudness run was observed.

**Reproducible:** ffmpeg's `ebur128` filter (`-af ebur128=peak=true`) gives integrated, LRA,
threshold and true peak by the same standard; `gainOffset` against which target (`-18`? the
89 tracks give `-22.32` → `0.84`, which no common target explains) is open.

## 9. Voice activity

**Binary.** `VoiceActivityDetectionManager`, *Voice Activity Detection Flac*, Silero VAD v4
(`https://files.plexapp.com/storage_ml/silero_vad/v4/silero_vad.onnx`, onnxruntime), part key
`pv:voiceActivityDetectionVersion`, used for *subtitle auto-sync*. The butler task
*ButlerTaskGenerateVoiceActivity* is disabled here and no part carries the key (**measured**).
Where the activity data goes was not found.

## 10. Ad markers

**Measured.** `analyze` logs *Invoking ad detection for Library 28 whose scan option is set to
[DVR files]* and calls `PUT …/addetect`, scheduled in an *AdDetection* job manager; for files
that are not DVR recordings nothing follows. Library setting `enableAdMarkerGeneration` (`0`
disabled, `1` recorded items, the default, `2` all items), server `GenerateAdMarkerBehavior`.
**Binary**: `Plex Commercial Skipper.exe` is comskip, with `Resources/comskip.ini`
(`detect_method=43`: black frame, logo, aspect ratio and the fuzzy combination; commercial
breaks between 25 and 600 s). No Live TV here, so out of scope with the DVR.

## 11. Butler

**Measured**, `GET /butler` (interval in days, window `ButlerStartHour` 2 to `ButlerEndHour` 5):

| Task | Every | Enabled | Analysis it triggers |
| --- | --- | --- | --- |
| `DeepMediaAnalysis` | 1 | yes | `--analyze-deeply --item N` per item without `ma:deepAnalysisVersion` (log: *Scheduling deep analysis for: …*) |
| `UpgradeMediaAnalysis` | 1 | yes | `--analyze` of items below the current `media_analysis_version` |
| `GenerateMediaIndexFiles` | 1 | yes | BIF (§4), when `GenerateBIFBehavior` is not `never` |
| `GenerateChapterThumbs` | 1 | yes | `--generate --chapter-thumbs-only --item N` (§5) |
| `ButlerTaskGenerateIntroMarkers` | 1 | yes | intro detection for new seasons and older versions (*Upgrading intro detection for %d items*) |
| `ButlerTaskGenerateCreditsMarkers` | 1, randomized | yes | credits (*Adding new credits markers*, *Upgrading credits markers*) |
| `ButlerTaskGenerateVoiceActivity` | 1, randomized | no | voice activity |
| `ButlerTaskGenerateAdMarkers` | 1 | yes | ad markers (*no libraries are enabled for ad marker generation, aborting task*) |
| `LoudnessAnalysis` | 1 | yes | `--analyze-loudness` |
| `MusicAnalysis` | 1 | yes | sonic analysis of tracks (`Music.tflite`) |
| `RefreshLocalMedia` | 3 | yes | local assets |
| `RefreshPeriodicMetadata` | 1, randomized | yes | agents (scanner side) |
| `ProcessAssets` | 1 | yes | not analysis |
| `GarbageCollectBlobs` | 7 | yes | orphaned blobs (fingerprints, subtitles) |
| `CleanOldBundles` | 7 | yes | orphaned `Media/` bundles |
| `GarbageCollectLibraryMedia`, `CleanOldCacheFiles`, `OptimizeDatabase`, `BackupDatabase`, `RefreshEpgGuides`, `RefreshLibraries` (off), `AutomaticUpdates` (off), `ButlerTaskCleanSupplementalLogFiles` (off) | | | maintenance, not analysis |

## What our tools reproduce

| Output | With | Status |
| --- | --- | --- |
| Track and container fields of the analysis | `ffprobe` (ffmpeg-plex) + `trace_headers` for H.264's `refFrames`, `codedWidth`, `codedHeight`, `hasScalingMatrix` | identical on the 3 test files and 38 samples, every `Media`, `Part` and `Stream` field of a lookup but the rates below and each account's track choice |
| Rates and duration of deep analysis | packet sizes and times from `ffprobe -show_entries packet` | identical on the test files; the reference shows them on 5 of 38 samples, the declared ones on the rest (§2) |
| `requiredBandwidths` | packet sizes | rule unknown |
| GoP file | packet flags and sizes | format known, not compared |
| OpenSubtitles hash | ffprobe's `format.hashes.oshash`, 128 KiB read | exact |
| Part `hash` | ffprobe's `format.hashes.content`, 128 KiB read | the published example; not compared with the reference's library |
| BIF | ffmpeg-plex, same command, own packer | command and format measured, file byte-identical between runs |
| Analysis thumbnails and art | ffmpeg-plex | positions approximately known, choice rule unknown |
| Chapter list | ffprobe `-show_chapters` | known; no chapter storage in our schema |
| Intro fingerprints | Chromaprint 1.5.1 algorithm 2 | format and coverage measured |
| Intro markers | fingerprints compared across a season (§6) | 99 % of the reference's found on its own fingerprints, about a second apart |
| Credits markers | `signalstats` on key frames, and the season's shared endings (§7) | the reference's rule unknown; close on the files measured |
| Markers from chapters | chapter titles in any language (§7, *From chapters*) | ours; 80 % within 10 s of the reference's where both have one |
| Loudness | ffmpeg `ebur128` | standard known, gain target unknown |

## Gaps in our schema

- Chapters (taggings type 9 / `pv:chapters`): no table.
- Analysis state: what the scan queued, and whether its headers are read, is `media_analysis`
  (no row: read as far as it can be). `media_analysis_version`, `ma:deepAnalysisVersion`,
  `pv:deepAnalysisDate` (an mtime), BIF state (`mi:indexes`, `mi:failureBIF*`),
  and `pv:creditsDetectionErrorCount` are not stored: a scanner deciding what to redo after an
  upgrade of its tools needs them. What intro and credits detection looked at, with its version
  and its failures, is `marker_detection`, per item: not imported, so an imported item without
  a marker of a kind is looked at again where its file can be read.
- Generated images (thumbnails, art, BIF, chapter images): no storage.
- `media.color_trc` exists on the reference media row; ours has it per track only.

## Open questions

- The buffer sizes behind `requiredBandwidths`, and the rule that levels off for the larger
  buffers.
- Which of the three analysis frames becomes the poster or backdrop (smallest file on three of
  three cases), and the film offsets, which did not reproduce at 25/50/75 %.
- How BIF JPEGs are packed (in PMS, after the transcoder): the quality is `-q 3`; whether
  anything else is applied is unknown, though the result is byte-stable.
- The reference's own intro matcher and its `threshold`: ours was fitted to its results, not
  read from its binary.
- Credits: which part of the video the reference samples, and the decision from the EAST
  features to a start; whether title cards before a film's last scene count.
- Loudness: the `gainOffset` target, and where the per-100 ms points are stored (no blob type
  for them exists here).
- Voice activity: where its output goes.
- Chapter thumbnails: frame position within the chapter, size, the chapter limit.

## Left changed on the reference

- Film 577986 (Soul, section 27), 2026-11-19: forced deep analysis (`--analyze-deeply --force
  --item 577986`) rewrote its track `bitrate`s to the measured ones (video 6702375 → 6699911,
  audio 256000 → 255977 and 768000 → 767936, subtitles → none, 69, 80), the media's
  (7726375 → 7723977) and its `duration` (6031568 → 6031567).
- Episode 578173 (section 28): forced deep analysis rewrote its track `bitrate`s (video 3208969 →
  3110461, subtitle 77 → 76), the media `bitrate` (3208969 → 3206539), the tracks' `updated_at`
  and its `GoP-0.xml` (same content); analysis bumped `changed_at`. Its `index-sd.bif` was
  deleted and regenerated byte-identical.
- New log file `Logs/Plex Media Scanner Loudness.log` (the loudness run's suffix).
- Requests that changed nothing: `PUT …/577986/credits`, `/voiceActivity`, `/analyzeLoudness`
  (`403`), `PUT …/577988/intro` (`404`).
