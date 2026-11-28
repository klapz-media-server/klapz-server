"""Dumps seasons of the reference library with the fingerprints and markers it stored.

Each season drawn at random gets, per episode, the Chromaprint fingerprint the reference's
intro detection compared (blob type 5, `docs/plex/scanner/analysis.md`, section 6) and the intro
and credits markers it found. `crates/core/examples/intro_replay.rs` runs our intro detection
over the same fingerprints and compares.

    python tools/dump_intro_fingerprints.py COUNT SEED OUT.json

Reads `db/` read-only. The output holds item numbers, durations and fingerprints, no title or
path; keep it under `captures/` all the same, as it comes from the library's database.
"""

import gzip
import json
import random
import sqlite3
import sys
from pathlib import Path

DB = Path(__file__).resolve().parent.parent / "db"


def connect(name):
    return sqlite3.connect(f"file:{(DB / name).as_posix()}?mode=ro", uri=True)


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    count, seed, out = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    library = connect("com.plexapp.plugins.library.db")
    blobs = connect("com.plexapp.plugins.library.blobs.db")
    seasons = [row[0] for row in library.execute("select id from metadata_items where metadata_type = 3")]
    random.Random(seed).shuffle(seasons)
    dumped = []
    for season in seasons:
        episodes = library.execute(
            """select item.id, part.id, part.duration
               from metadata_items item
               join media_items media on media.metadata_item_id = item.id
               join media_parts part on part.media_item_id = media.id
               where item.parent_id = ? and item.metadata_type = 4
               order by item."index" """,
            (season,),
        ).fetchall()
        rows = []
        for item, part, duration in episodes:
            blob = blobs.execute(
                "select blob from blobs where blob_type = 5 and linked_id = ?", (part,)
            ).fetchone()
            if not blob:
                continue
            values = [int(value) for value in gzip.decompress(blob[0]).decode().split(",") if value]
            markers = library.execute(
                """select text, time_offset, end_time_offset, extra_data from taggings
                   where metadata_item_id = ? and text in ('intro', 'credits')
                   order by time_offset""",
                (item,),
            ).fetchall()
            rows.append({"item": item, "part": part, "duration": duration, "fp": values, "markers": markers})
        # Fewer than four episodes is hardly a season to compare.
        if len(rows) >= 4:
            dumped.append({"season": season, "episodes": rows})
        if len(dumped) >= count:
            break
    with open(out, "w", encoding="utf-8") as file:
        json.dump(dumped, file)
    print(f"{len(dumped)} seasons, {sum(len(season['episodes']) for season in dumped)} episodes")


if __name__ == "__main__":
    main()
