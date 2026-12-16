"""Turn journal.toml into Core Memory SourceEvents, one per statement.

    journal_to_events.py <journal.toml> <scope> <events.jsonl>

Each sitting is a session of its own. It starts at nine on its day, and its
statements follow three minutes apart, in the order written.
"""

import datetime
import json
import sys
import tomllib

BASE = datetime.datetime(2024, 5, 6, 9, 0, tzinfo=datetime.timezone.utc)
STEP = datetime.timedelta(minutes=3)
# Who speaks: the owner, and the assistant she works with.
ACTORS = {"Maya": ("human", "user"), "Kit": ("agent", "assistant")}


def events(journal, scope):
    out = []
    for n, sitting in enumerate(journal["sitting"], 1):
        begins = BASE + datetime.timedelta(days=sitting["day"])
        for i, said in enumerate(sitting["said"]):
            kind, role = ACTORS[said["by"]]
            out.append(
                {
                    "scope": scope,
                    "source_ns": "journal/v1",
                    "external_id": said["id"],
                    "profile_id": "core.chat_transcript",
                    "occurred_at": {"at": (begins + i * STEP).strftime("%Y-%m-%dT%H:%M:%SZ"), "precision": "second"},
                    "actor": {"id": said["by"], "kind": kind, "role": role},
                    "media_type": "text/plain",
                    "content": {"text": said["text"]},
                    "structure": {"session": f"sitting-{n}"},
                    "parser_contract_version": "journal/1",
                }
            )
    return out


def main(path, scope, out):
    with open(path, "rb") as f:
        journal = tomllib.load(f)
    written = events(journal, scope)
    ids = [e["external_id"] for e in written]
    if len(ids) != len(set(ids)):
        sys.exit("journal.toml: a statement ID is used twice")
    with open(out, "w", encoding="utf-8") as f:
        for e in written:
            f.write(json.dumps(e, ensure_ascii=False) + "\n")
    print(f"{len(written)} events")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])
