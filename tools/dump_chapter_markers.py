"""Dumps the films and episodes of the reference library that have named chapters, with the
intro and credits markers it found on them.

`crates/core/examples/chapter_replay.rs` reads what the chapters name, as detection does
(`detection::chapters`), and compares it with those markers.

    python tools/dump_chapter_markers.py OUT.json

Reads `db/` read-only. The output holds chapter titles, which name scenes of the library's
films and episodes: keep it under `captures/`, which is not versioned.
"""

import collections
import json
import sqlite3
import sys
from pathlib import Path

DB = Path(__file__).resolve().parent.parent / "db" / "com.plexapp.plugins.library.db"
CHAPTER, MARKER = 9, 12
MOVIE, EPISODE = 1, 4


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    library = sqlite3.connect(f"file:{DB.as_posix()}?mode=ro", uri=True)
    chapters = collections.defaultdict(list)
    for item, start, end, title in library.execute(
        """select taggings.metadata_item_id, taggings.time_offset, taggings.end_time_offset, tags.tag
           from taggings join tags on tags.id = taggings.tag_id
           where tags.tag_type = ? and tags.tag != ''""",
        (CHAPTER,),
    ):
        chapters[item].append({"title": title, "start_ms": start or 0, "end_ms": end or 0})
    markers = collections.defaultdict(list)
    for item, kind, start, end in library.execute(
        """select metadata_item_id, text, time_offset, end_time_offset from taggings
           where tag_id in (select id from tags where tag_type = ?)""",
        (MARKER,),
    ):
        markers[item].append({"kind": kind, "start_ms": start, "end_ms": end})
    kinds = dict(library.execute("select id, metadata_type from metadata_items"))
    durations = dict(
        library.execute("select metadata_item_id, max(duration) from media_items group by metadata_item_id")
    )
    dumped = [
        {
            "episode": kinds[item] == EPISODE,
            "duration_ms": durations[item],
            "chapters": named,
            "markers": markers.get(item, []),
        }
        for item, named in chapters.items()
        if kinds.get(item) in (MOVIE, EPISODE) and durations.get(item)
    ]
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        json.dump(dumped, out, ensure_ascii=False)
    print(f"{len(dumped)} items")


if __name__ == "__main__":
    main()
