#!/usr/bin/env python3
"""Regenerate data/findings.json, the generated block of INDEX.md and
humans_read_this_first.html from findings/, data/passes.json and
data/timeline.json. With --check, fail if any of them is out of date."""

from __future__ import annotations

import sys
from typing import Any

import review_lib as lib


def outputs(
    findings: list[dict[str, Any]] | None = None,
    passes: list[dict[str, Any]] | None = None,
    timeline: list[dict[str, Any]] | None = None,
) -> dict[str, str]:
    loaded_findings = lib.load_findings() if findings is None else findings
    loaded_passes = lib.load_passes() if passes is None else passes
    loaded_timeline = lib.load_timeline() if timeline is None else timeline
    return {
        "data/findings.json": lib.render_findings_json(loaded_findings),
        "INDEX.md": lib.render_index(loaded_findings, loaded_passes),
        "humans_read_this_first.html": lib.render_humans(
            loaded_findings, loaded_passes, loaded_timeline
        ),
    }


def main() -> int:
    check = "--check" in sys.argv[1:]
    stale = []
    for relative, content in outputs().items():
        path = lib.ROOT / relative
        current = path.read_text(encoding="utf-8") if path.exists() else None
        if current == content:
            continue
        if check:
            stale.append(relative)
        else:
            path.write_text(content, encoding="utf-8")
            print(f"wrote {relative}")
    if stale:
        print("out of date (run scripts/update_humans_read_this_first.py): " + ", ".join(stale))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
