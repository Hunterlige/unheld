#!/usr/bin/env bash
# Time unheld on Home Assistant against only parsing the same files with ast.
set -euo pipefail
cd "$(dirname "$0")/.."
data=bench/data
[ -d "$data/homeassistant" ] ||
  uv pip install --quiet --no-deps --python 3.14 --target "$data" homeassistant==2026.12.3
uv sync --quiet
hyperfine --warmup 1 --runs 5 --export-json "$data/hyperfine.json" \
  -n ast ".venv/bin/python bench/parse.py $data/homeassistant" \
  -n unheld ".venv/bin/python bench/check.py $data"
