[![CI](https://github.com/Hunterlige/unheld/actions/workflows/ci.yml/badge.svg)](https://github.com/Hunterlige/unheld/actions/workflows/ci.yml)
[![PyPI](https://badge.fury.io/py/unheld.svg)](https://pypi.org/project/unheld/)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Python versions](https://img.shields.io/badge/python-3.11%20%7C%203.12%20%7C%203.13%20%7C%203.14%20%7C%203.15-blue)](https://pypi.org/project/unheld/)

# unheld

Finds slow calls made while something meant to be held briefly is held, such as an HTTP
request made inside a database transaction. You write the rules, and it follows calls
through functions, methods and imports to the one that breaks them.

- ⚡️ Checks Home Assistant's 11,206 files in 0.36 s, 11x faster than Python parses them
- 🔎 Finds calls made indirectly, and prints the path to each
- 🧩 Rules for anything held by `async with`: transactions, locks, timeouts
- 🪶 A Rust core, installable via pip, with no Python dependencies
- 🐍 Python 3.11 to 3.15
- 🧵 Reads files in parallel, without running them

<p align="center">
  <picture align="center">
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Hunterlige/unheld/main/assets/benchmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Hunterlige/unheld/main/assets/benchmark-light.svg">
    <img alt="Shows a bar chart with benchmark results." src="https://raw.githubusercontent.com/Hunterlige/unheld/main/assets/benchmark-light.svg">
  </picture>
</p>

<p align="center">
  <i>Checking Home Assistant 2026.12.3 (11,206 files), next to only parsing it with Python's <code>ast</code>. <a href="bench/README.md">Details</a>.</i>
</p>

## Install

```bash
pip install unheld
```

## Usage

```python
from pathlib import Path

import unheld

SESSION = unheld.Held(
    "database session",
    opened_by=("*_session",),  # async with db.write_session():
    passed_as=("session", "orm.Session"),  # a parameter's name, or its annotation
)

RULE = unheld.Rule(
    "no-slow-call-in-a-session",
    held=SESSION,
    forbids=("StripeClient", "*ServiceStub", "app.store.write", *unheld.HTTP),
    fix="Close the session, make the call, then write in a new session.",
    exceptions={"app.legacy.sync": "moves to the outbox next quarter"},
)

report = unheld.check(Path("src").rglob("*.py"), root="src", rules=[RULE])
for finding in report.findings:
    print(finding)
```

```
src/app/billing.py:41: Billing.cancel calls self._sync -> Billing._sync -> StripeClient.update in the database session held from line 39
```

## What `forbids` can name

| Written | Forbids |
| --- | --- |
| `StripeClient`, an ordinary class in the code | its async methods, and its subclasses' |
| `Billing`, a class in the code with abstract methods | its abstract async methods |
| `AsyncWorkOSClient`, a class from elsewhere | every call through it |
| `*ServiceStub` | every call through a class whose name ends so |
| `Client.sign` | that method |
| `app.store.write`, `httpx.get` | that function |

`unheld.HTTP` names the requests of aiohttp, httpx, httpx2 and requests.

## What it cannot see

- A value whose type it cannot tell: an element of a container, or what a function returns.
- A thing held other than by `async with` or as a parameter.
- Code outside `paths`.

A class is known by its name alone, so two classes with one name are read as one. A class from
elsewhere that is misspelled is not reported, since nothing says it should exist.

## Building from source

Building needs a Rust toolchain. `uv sync` builds the extension with [maturin](https://www.maturin.rs/) and rebuilds it when
files under `crates/` change.

```bash
uv sync
uv run pytest
uv run pre-commit run --all-files
```

`crates/unheld` is the checker, `crates/unheld-python` its binding, and `python/unheld` the
public interface. The Ruff parser crates are pinned exactly, as any of their releases may
change their API.

## License

MIT. unheld parses Python with [Ruff](https://github.com/astral-sh/ruff)'s parser.
