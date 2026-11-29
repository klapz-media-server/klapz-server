---
paths:
  - "crates/core/src/detection.rs"
  - "crates/core/src/detection/**"
  - "crates/core/examples/intro_replay.rs"
  - "crates/core/examples/chapter_replay.rs"
  - "crates/db/src/detection_repository.rs"
  - "crates/db/tests/detection.rs"
  - "crates/api/src/detection.rs"
  - "crates/api/tests/marker_detection.rs"
  - "crates/api-plex/src/detection.rs"
  - "crates/scanner/src/engine/fingerprint.rs"
  - "crates/scanner/src/engine/frames.rs"
  - "tools/dump_intro_fingerprints.py"
  - "tools/dump_chapter_markers.py"
---

# Intro and credits detection

How the reference does it and how close we come: `docs/plex/scanner/analysis.md`, §6 and §7.

- **In the server, after the analysis.** `core::detection::BackgroundDetection`, owned by
  `BackgroundScans`, takes seasons and films awaiting a kind whose files' headers are all read;
  a season is the unit of work, since its episodes are compared.
- **Chapters first.** A chapter whose title names an intro or credits in whatever language
  (`Intro`, `Générique de fin`, `Abspann`, `オープニング`, `Intro Start`…) gives that marker
  (`detection::chapters`: folded aliases, numbering dropped, qualifiers, bounds by position). A
  file whose chapters answer every kind it awaits is not opened. The reference reads no chapter
  title.
- **Then the files**, through `MediaAnalyzer`: ffmpeg-plex's Chromaprint (`fingerprint`, from a
  point over a length) and `signalstats` on key frames (`frame_signals`). Only the comparison
  runs in the server, on a blocking thread. Intros are the opening a season's episodes share
  (`detection::intro`); credits are names on black in a file's last quarter, joined for an
  episode by the ending its season shares (`detection::credits`).
- **What was looked at** is `marker_detection`, per item and kind, a "none" and failures
  included; three failures and an item is not read again until asked.
- **A marker set by hand or imported is the item's own**: never replaced, its item not looked at
  for that kind.
- **Settings**: `markers.intros.enabled`, `markers.credits.enabled` (per library, a library's own
  value replacing the server's) and `markers.detection.concurrency` (films or seasons at once),
  read at every round. A library being walked, cancelled, or with a file that cannot be opened
  waits for its next scan.
- **On demand**: `detectMarkers` (Plex's `PUT …/intro`, `…/credits`), `force` replacing what
  detection or an import found; `klapz-server detect ID` without serving.
- Not yet: the reference's `pv:intros` / `pv:credits` are not imported, so an imported item
  without a marker is looked at again; `DELETE /library/sections/{id}/intros`.
