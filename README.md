[![CI](https://github.com/Hunterlige/unheld/actions/workflows/ci.yml/badge.svg)](https://github.com/Hunterlige/unheld/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/unheld?cacheSeconds=3600)](https://pypi.org/project/unheld/)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Python versions](https://img.shields.io/badge/python-3.11%20%7C%203.12%20%7C%203.13%20%7C%203.14%20%7C%203.15-blue)](https://pypi.org/project/unheld/)

# unheld

Finds slow calls made while something meant to be held briefly is held, such as an HTTP
request made inside a database transaction. You write the rules, and it follows calls
through functions, methods and imports to the one that breaks them.

- ⚡️ Checks Home Assistant's 11,206 files in 0.36 s, 11x faster than Python parses them
- 🔎 Finds calls made indirectly, and prints the path to each
- 🧩 Rules for anything held by `with` or `async with`: transactions, locks, timeouts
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

Say what is held, and what must not be called while it is:

```python
# check.py
import sys
from pathlib import Path

import unheld

rule = unheld.Rule(
    "no-request-in-a-transaction",
    held=unheld.Held("transaction", opened_by=("*_session",)),
    forbids=unheld.HTTP,
)

report = unheld.check(Path("src").rglob("*.py"), root="src", rules=[rule])
print(*report.findings, sep="\n")
sys.exit(not report.ok)
```

Given this code:

```python
# src/billing.py
import httpx


async def cancel(db, order):
    async with db.write_session() as session:
        await session.delete(order)
        await notify(order)


async def notify(order):
    async with httpx.AsyncClient() as client:
        await client.post("https://example.com/cancelled", json=order.id)
```

`python check.py` prints the call and the path to the request:

```
src/billing.py:8: cancel calls notify -> notify -> client.post in the transaction held from line 6
```

### What is held

`opened_by` names what a `with` or `async with` opens, whether or not it is called.
`*_session` matches `db.write_session()`, and `*lock` matches `self.lock`.

### What a rule forbids

| `forbids` | Forbids |
| --- | --- |
| `asyncio.sleep`, `app.images.resize` | that function |
| `Cache.refresh` | that method |
| `Mailer`, a class in your code | its async methods and its subclasses' |
| `Storage`, an abstract class in your code | its abstract async methods |
| `Redis`, a class from a library | every call through it |
| `*Client` | every call through a class whose name ends in `Client` |
| `*unheld.HTTP` | requests made with aiohttp, httpx, httpx2 or requests |

A class in your code forbids only async methods. Name any other method, as in `Mailer.send`.

### What runs while it is held

A function passed to a call counts as run if the call's result is awaited, returned or used.
It does not if the result is dropped or stored, since it then runs later:

```python
await retry(self.fetch)  # runs fetch
self.cancel = call_later(5, self.fetch)  # does not
```

### Options

- `Held(passed_as=("session", "AsyncSession"))` also covers functions handed the held thing,
  by an unannotated parameter's name or by its annotation.
- `Rule(exceptions={"app.legacy.import_orders": "why"})` allows a function to break the rule. An
  exception that is no longer needed is reported.

## Limitations

unheld does not see:

- a value whose type it cannot tell, such as an element of a container
- a function run right away by a call whose result is dropped, such as `each(items, self.save)`
- a thing held without a `with` block, such as by `lock.acquire()` or a decorator

It knows a class by its name alone, so two classes with one name are read as one.

## License

MIT. unheld parses Python with [Ruff](https://github.com/astral-sh/ruff)'s parser.
