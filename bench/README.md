# Benchmarks

`bench.sh` downloads Home Assistant 2026.12.3 and times two processes on its 11,206 files:

- `check.py` runs unheld with one rule: no thread work started under a timeout.
- `parse.py` only parses each file with Python's `ast`, which any checker written with
  `ast` has to do first.

```bash
bench/bench.sh
uv run bench/plot.py bench/data/hyperfine.json
```

Median of 5 hyperfine runs on an Apple M4 Max (14 cores), Python 3.14:

| | time | memory |
|---|---:|---:|
| `ast.parse` | 3.71 s | 75 MiB |
| unheld | 0.37 s (10×) | 375 MiB |

unheld reads files in parallel and `parse.py` does not, so a CI runner with fewer cores
will see a smaller speedup.
