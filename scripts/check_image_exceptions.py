#!/usr/bin/env python3
"""Fail CI when any active image advisory exception lacks a valid future review deadline."""
from datetime import date
from pathlib import Path
import re

config = (Path(__file__).resolve().parents[1] / '.grype.yaml').read_text()
has_exceptions = bool(re.search(r'^\s*-\s*vulnerability:', config, re.MULTILINE))
if not has_exceptions:
    if not re.search(r'^ignore:\s*\[\]\s*$', config, re.MULTILINE):
        raise SystemExit('.grype.yaml has no vulnerability entries but does not declare `ignore: []`')
    print('Zero runtime image advisory exceptions active in .grype.yaml')
    raise SystemExit(0)

match = re.search(r'^# Review by: (\d{4}-\d{2}-\d{2})$', config, re.MULTILINE)
if not match:
    raise SystemExit('Image advisory exceptions need a review date and SECURITY.md rationale')
deadline = date.fromisoformat(match[1])
if date.today() >= deadline:
    raise SystemExit(f'Image advisory review expired on {deadline}; recheck exposure and available updates')
print(f'Image advisory exceptions must be reviewed before {deadline}; see SECURITY.md')
