# Repository tool (`tools/repo`)

Project ID: `repo` (Python, uv). Read the [README](README.md) and the `whalerein-repo` skill first.

- Every public command must have help text with examples, support `--json`, and keep stdout to one JSON result with progress on stderr.
- Register new commands in `src/repo/cli.py` and cover them in `tests/`.
- Project selection logic lives in `src/repo/ci.py`; `./repo plan` (`src/repo/suggest.py`) reuses it, so change selection rules in one place.
- Iterate: `./repo check repo`, `./repo test repo --only TEXT`. Finish once: `./repo test repo --coverage` (≥90%).
