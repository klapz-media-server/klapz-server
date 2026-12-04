---
paths:
  - "crates/core/src/stream.rs"
  - "crates/core/src/playback.rs"
  - "crates/core/src/lifecycle.rs"
  - "crates/core/src/bitrate.rs"
  - "crates/api/src/stream.rs"
  - "crates/api/src/playback.rs"
  - "crates/server/src/streams.rs"
  - "crates/server/src/callbacks.rs"
  - "crates/db/src/playback_repository.rs"
  - "crates/api-plex/src/playback.rs"
  - "crates/api-plex/src/timeline.rs"
  - "crates/api-plex/src/sessions.rs"
  - "crates/api-jellyfin/src/playback.rs"
  - "crates/db/tests/playback.rs"
---

# Streams and playback sessions

- **Started on the official API.** `startStream` (direct play, direct stream or transcode,
  decided from the file and the player's limits; `quality`: `FIXED`, `SERVER_ADAPTIVE`,
  `CLIENT_ADAPTIVE`) reaches the media engine through the `core::stream::StreamEngine` port,
  implemented by `server::streams` over the transcoder. Plex's `start.mpd` / `start.m3u8` answer
  `307` to `/streams/{id}/manifest.mpd` or `master.m3u8`: the binding builds no manifest.
- **A stream carries its markers**, where the reference's carry none: `StreamObject.markers`
  (bookmarks included, so direct play has them), and in a conversion's manifests the work's own
  under `urn:klapz:marker` — a DASH `EventStream` per kind, an HLS `EXT-X-DATERANGE` per marker
  dated from an `EXT-X-PROGRAM-DATE-TIME` of the epoch. Without markers, manifests are unchanged.
- **A stream is read at its own address**, `/streams/{id}/…?token=<stream secret>`, never the
  account's token: players hand those URLs to components that never see the account.
- **Transcoder callbacks** `/transcoder/{session}/{run}/…` (`server::callbacks`) carry no token
  and answer only on loopback, to the id of a running session.
- **One end path: `core::lifecycle`.** Whatever ends a session or its stream (player stop,
  `stopStream`, Plex `/stop` or `state=stopped`, replacing start, owner termination, expiry
  sweep, idle stream, server shutdown) stops the process, forgets addresses and secret, frees the
  directory and deletes the row, under the per-key `SessionLocks`. An automatic end re-checks
  its reason under the lock. Never end one half without the other.
- **Sessions are rows** (`playback_session`): every sign of life pushes `expires_at` 300 s, a
  `/streams` read counts at most every 30 s, a sweep every 30 s ends what expired and removes
  orphan transcode directories; startup and Ctrl-C clear everything. Client session ids are
  stored under a per-user name.
- **Termination** (`terminatePlaybackSession`, owners): the stream stops at once, the row stays
  so the next timeline carries `terminationCode` 2006 and the reason; a start under its key is
  refused meanwhile.
- A chunk whose process ended is refused after 5 s (not at once, so players don't spin); a
  running process keeps 20 s; an unknown or stopped session is `404` at once.
- **A copy's DASH codecs and type are the transcoder's** (read from the manifest it writes).
  Written empty, the copy is left out beside encodes (players drop a representation they cannot
  name) and logged; HEVC from Matroska needs klapz-ffmpeg's hvcC codec string.
- **Dolby Vision is kept only for a player that names its profile** (`dolbyVisionProfiles`,
  over DASH): the copy is muxed with `-strict unofficial` (else no `dvcC`/`dvvC` box), profile 5
  under the `dvh1` sample entry (else the box is refused), others under HEVC's. ffmpeg cannot
  name it, so the server announces `dvh1.PP.LL` from the analysis instead of the transcoder's
  codecs. Such a player counts as displaying HDR (`StreamOrder::displays_hdr`). Without it,
  nothing changes: no box, the base layer's codecs.
- **Copied VP8 goes in WebM segments** (`-dash_segment_type auto`, files `.webm`, served
  `video/webm`) beside MP4 encodes and audio: no browser reads VP8 from MP4, and ffmpeg cannot
  write it there. Needs klapz-ffmpeg's two WebM fixes: a delayed header written before a flush
  (every WebM DASH output segfaulted before it), and a WebM track's language in `Language`, not
  `LanguageBCP47` (Chrome refused every init segment).
- Quality follows a fixed ladder of sizes and bitrates measured on the reference; adaptive rules
  live in `transcoder::adapt` (see `docs/plex/spec-gaps.md`). A fallback is always `NO_FALLBACK`.
- `transcoder.h264.preset` and `transcoder.h264.crf` are read at every start (`settings`), passed
  as `transcoder::plan::H264Tuning`, never as stored text. An empty CRF leaves each rung its
  measured factor; a chosen one applies to every rung, under its bitrate cap.
- `transcoder.tone_mapping.*` is read at every start into `ToneMapping` / `ToneMap` (see the
  transcoder rule). `StartStreamInput.hdr` only decides whether an HDR copy may be kept; every
  HDR encode is tone-mapped unless the owner turned that off. Dolby Vision profile 5, and HLG
  when the transcoder has no `zscale`, stay `Unsupported` and are logged when sent to an SDR
  display.
