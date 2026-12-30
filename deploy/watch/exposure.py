#!/usr/bin/env python3
"""Count distinct confirmations possibly outside the archive, using independent records."""

import csv
import sys
from datetime import datetime
from pathlib import Path


def utc(text):
    stamp = datetime.fromisoformat(text)
    if stamp.utcoffset() is None:
        raise ValueError("timestamps must include a time zone")
    return stamp


def exposure(rows, safe, end):
    if safe > end:
        raise ValueError("archive boundary after end")
    at_risk = set()
    for row in rows:
        key = row["key"].strip()
        if not key:
            raise ValueError("empty key")
        if safe <= utc(row["confirmed_at"]) <= end:
            at_risk.add(key)
    return (end - safe).total_seconds() / 60, len(at_risk)


if __name__ == "__main__":
    _, journal, boundary, stop = sys.argv
    with Path(journal).open(newline="") as source:
        minutes, count = exposure(csv.DictReader(source), utc(boundary), utc(stop))
    print(
        f"{minutes:.2f} minutes exposed, {count} distinct confirmations in the supplied journal"
    )
