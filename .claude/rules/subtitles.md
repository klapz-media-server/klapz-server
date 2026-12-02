---
paths:
  - "crates/core/src/translation.rs"
  - "crates/translator/**"
  - "crates/api/src/translation.rs"
  - "crates/server/src/translations.rs"
  - "crates/server/src/subtitle_files.rs"
  - "crates/transcoder/src/subtitle.rs"
  - "crates/scanner/src/engine/subtitles.rs"
  - "crates/api-plex/src/subtitles.rs"
  - "crates/api-jellyfin/src/subtitles.rs"
---

# Subtitles read apart, and translated by a language model

- **One engine reads a subtitle out of a file**: `klapz_scanner` (`engine/subtitles.rs`). The
  analysis' `extract_subtitles` writes every track a format holds alone, as muxed; a player's
  own `extract_subtitles_as` (formats asked, pictures as TTML) and `decode_teletext` (a page
  from a copy of its stream). Never another way.
- **Where it is kept: the server's extracts, by content hash** (`KLAPZ_EXTRACTS_DIR`,
  `{hash[..2]}/{hash}/`), shared with the analysis. `subtitles/stream-{i}.{ext}` is the
  analysis' and is read as it is when it is the format asked; `converted/` holds what was
  converted for a player, within 2 GiB, least recently read pruned first; `translations/` holds
  `{source}_ai_{language}.srt`, never pruned. A file without a hash is kept under `path-{digest}`
  with its size and time in each name. Pruning touches `converted/` only.
- **Read apart at `GET /subtitles/{id}.{srt|vtt|ass|ttml}`**, `id` the `MediaStream`'s global
  id: extracted, converted or translated if it has to be. No ticket: the caller's own
  credential, as `token` in the query (a session, a Plex or a Jellyfin token, tried on that path
  alone), or its cookie. Rights are the official API's (`klapz_api::translation::subtitle_request`,
  not a resolver since it holds paths); anything the caller cannot read is a `404`. Served UTF-8
  with its type and `nosniff`. The adapters answer `307` there with the token they were given.
- **Translation is the repo owner's design.** An owner switches it on and chooses the languages,
  the provider (`genai`, `klapz-translator`), the model and the key it brings
  (`subtitles.translation.*`, the key a `Secret`). Every file with a complete text subtitle
  (never pictures, forced or hearing-impaired) then lists one more subtitle per allowed language
  its source is not in (`MediaStream.translation`, `(AI)` on Plex, `AI` on Jellyfin). Source: the
  original audio's language, else English, else the first. No row holds such a track: its id is
  derived from its file and its language's slot (from 2^48), so `LANGUAGES` is only appended to.
- **First read**: the source is extracted as SRT through the engine, sent in batches (60 cues
  or 4,000 characters, 4 in flight, 8 requests server-wide), and each batch is streamed once
  those before it are back; whole, the file is written then renamed into `translations/`, and
  every later read, every user's, comes from there. A failed run keeps nothing. Burned in
  (`startStream`), a translation is waited for whole. Without a translation set up, `503`.
- Parsing the SubRip ffmpeg wrote is not parsing a media file: the cues are the engine's output.
