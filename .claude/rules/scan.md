---
paths:
  - "crates/scanner/**"
  - "crates/core/src/scan.rs"
  - "crates/core/src/scan/**"
  - "crates/core/src/files.rs"
  - "crates/core/src/library.rs"
  - "crates/core/src/teletext.rs"
  - "crates/core/src/chapter.rs"
  - "crates/db/src/scan_repository.rs"
  - "crates/db/src/scan_repository/**"
  - "crates/db/tests/scan*.rs"
  - "crates/server/src/analyzer.rs"
  - "crates/server/src/extracts.rs"
  - "crates/server/src/files.rs"
  - "crates/server/src/commands.rs"
  - "crates/api/src/scan.rs"
  - "crates/api/src/library_management.rs"
  - "crates/api/src/server_directories.rs"
  - "crates/api-plex/src/scan.rs"
  - "docs/plex/scanner/**"
  - "tools/capture_scan_samples.py"
---

# Libraries, scanning and file analysis

How Plex does each part: `docs/plex/scanner/discovery.md`, `matching.md`, `analysis.md`.

## Media files are touched only by `klapz-ffmpeg` — no exception

The server never opens a media file to look inside it. Every action on one (probing, hashing,
measuring, decoding, extracting a track, subtitle, attachment, artwork or frame) goes through
`klapz-ffmpeg` or its ffprobe (`klapz-ffmpeg -probe`), run as children by
`klapz-scanner` (`engine/`: `probe`, `identify`, `loudness`, `fingerprint`, `extract_subtitle(s)`,
`extract_subtitles_as` and `decode_teletext` for players and translations (see the subtitles rule),
`preview_index`, `chapter_thumbs`, `artwork`) and read into `klapz_scanner::report`. No
container/codec crate (`mp4`, `matroska`, `symphonia`, libav…), no hand-written byte parser. A
need ffmpeg-plex does not meet is a patch to ffmpeg-plex. The scanner creates no directory,
overwrites nothing, reaches no network, holds no state; every child dies with its future.
The walk itself reads names, sizes and times only, and opens no media file; the one file it
reads is `.plexignore` (`MAX_IGNORE_FILE`).

## Files and roots

- Library files only through `core::files::LibraryFiles` (`server::files::LocalFiles` today). A
  root is a backend string, below it a `RelativePath` that cannot climb out; the scan never
  builds a filesystem path.
- Roots are one of the two places a path is accepted (owners only, `createLibrary` /
  `updateLibrary`; `library::checked_roots`: 1–32, resolved by `resolve_root`, repeats kept
  once, none inside another). The other is `serverDirectories` (`list_directories`: names and
  paths only, hidden ones left out, `MAX_LISTED_DIRECTORIES`). Neither is a precedent.
- No roots change and no deletion while `SCANNING`. Deletion ends playbacks through
  `core::lifecycle` first, then removes everything of the library in one transaction; watch
  state and ratings (keyed by work) stay; files on disk are never touched.

## The scan (`core::scan`)

- One per library, in the background (`BackgroundScans`), lists before it reads: a library is
  browsable from names, sizes and times alone. Skip rule: a directory whose media kept names,
  sizes and mtimes is not looked at again.
- Grouping by the measured naming rules in `scan::layout` (CleanName, stacking, versions, 18
  episode patterns, dates, sidecars, `.plexignore`). Writes through `ScanRepository`, items via
  `db::write`.
- Removal is refused when a whole root is unreachable or the parent directory unreadable; an
  unreadable directory is skipped; a failed listing stops the scan into `Library.scanFailure`.
  A walk step over 30 s is a dead share.
- New/changed/forced files queue in storage, one row per task left (`media_task`,
  `scan::MediaTask`). `BackgroundAnalysis` does one task per file at a time, each kind in its own
  pool sized by `analysis.concurrency.{headers,deep,subtitles,preview_thumbnails}` (2/1/1/1,
  1–16), read before every round. Headers first (`MediaAnalyzer`, ≤ 1 min, always), which queue
  what the file calls for: packets (deep, ≤ 10 min, headers standing if it cannot finish),
  embedded subtitles, seeking thumbnails (BIF).
- Seeking thumbnails are served by content hash at `/previews/{hash}/{ms}` (`server::extracts`),
  the picture nearest the time, read from our own BIF by `klapz_scanner::PreviewIndex` (offsets
  checked, pictures capped at 1 MiB); `MediaFile.previewThumbnails` says where, when one exists.
  Each picture is filed at its frame's own time (`-frame_pts`, milliseconds): Plex files the
  last key frame before a time at that time. From every frame decoded by default;
  `analysis.preview_thumbnails_key_frames_only` (per library) takes each interval's first key
  frame instead, several times faster.
- What decodes a file's video (BIF, frame signals, posters, chapter images) names libdav1d for
  AV1 on that track (`engine::Picture`): ffmpeg's own AV1 decoder only drives hardware.
  Every picture drawn from it (BIF, posters, chapter images) is tone-mapped when HDR
  (`Picture::to_sdr`, after scaling: the transcoder's default `tonemap`, HLG through `zscale`);
  Dolby Vision profile 5 stays as decoded. Frame signals are not.
- Subtitles and thumbnails go through `MediaExtractor` and live on disk by content hash, not in
  storage (`server::extracts`, `KLAPZ_EXTRACTS_DIR`), built in a working directory and moved in
  whole; found there, not made again for any copy. A file without a content hash has its
  headers read again for it (`ScanRepository::store_content_hash`, the task left queued);
  still none, no extraction.
- Each task, the queue's or a player's read, and each item being matched is an `Activity`
  while it runs (`ActivityWork::{File, Matching}`, one id sequence in `scan::Activities`;
  `ScanControl::activities`, `activities` on the official API, for a library's admins), gone
  when its work ends, aborted included.
- **On demand**: `runMediaTasks` (a library, a film, an episode, a season or a series; Plex's
  `…/analyze` and `…/index`) queues tasks marked `requested` (`media_task.requested`, migration
  `m0056`): taken before the rest of their kind, whatever their setting, the library's pause
  lifted. Headers asked for queue their follow-ups as usual, under the settings. What is kept
  for a content is not made again.
- `analysis.deep`, `analysis.subtitles`, `analysis.preview_thumbnails` switch tasks on and off,
  server-wide and per library: a task switched off stays queued; a change wakes the queue
  (`ScanControl::settings_changed`).
- A result from a file changed since is dropped; scan and analysis write in turn; a library
  being walked is not read. `startStream` / `readMediaFile` read headers at once without
  waiting.
- Failures are classified: the media's (recorded on the file), the tools' (queue held), the
  file's absence (library waits for next scan). Cancel drops scan and matching at once.
- The walk only lists. A walk that ends hands the library to its matching
  (`scan::matching::BackgroundMatching`): `scanning` is the walk alone, so a library is
  browsable and rescannable while items wait on a provider. Its plan (films or series without a
  record) becomes one task per item, as many at once over every library as
  `matching.concurrency` says (4, 1–16, read before each item; a change wakes it). Nothing is
  queued in storage: the next walk plans again what was not matched. A new scan, `cancel` and
  `forget` drop the library's matching and its items' tasks; finished items keep their record.
  `runMediaTasks` refuses `METADATA_MATCHING` (`NOT_A_FILE_TASK`).
- `force` analyzes every file again; Plex's `refresh?path=` is `403`.

## Deliberate rules on stored tracks

- Rates and durations stored are the deep analysis' measured ones, not the declared ones.
- One untagged audio track + a whole word of the filename: `VFQ` → `fr-CA`; `VFF`, `VFI`,
  `FRENCH`, `TRUEFRENCH` → `fr-FR`; `VFQ` wins; a tag or a second audio track disables it
  (`scan_repository::analysis::dub_language`).
- Teletext: one subtitle row per page ffprobe-plex names (declared, then undeclared), sharing the
  stream's `index` (`track_rows`).
- What ffprobe states as printed is kept beside Plex's reading (`stated`), for Jellyfin.
- A chapter keeps its title in every language its file names it (`item_chapter_title`,
  migration `m0054`), read from ffmpeg-plex's `title-{language}` tags, normalized as a track's
  language and cleared a language at a time as numbered titles are; published as
  `Chapter.titles` and in Apple's chapter document. `Chapter.title`, Plex's `tag` and
  Jellyfin's `Name` keep the reference's one title (`docs/plex/scanner/analysis.md`, *Chapters*).

Fixtures are real ffprobe output (`crates/scanner/tests/fixtures`, `crates/db/tests/scan_samples.rs`),
captured by `tools/capture_scan_samples.py`.
