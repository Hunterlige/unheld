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
- 🧩 Rules for anything held by `with`, `async with` or a decorator: transactions, locks, timeouts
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

import unheld

rule = unheld.Rule(
    "no-request-in-a-transaction",
    held=unheld.Held("transaction", opened_by=("*_session",)),
    forbids=unheld.HTTP,
    fix="Send it after the block, or from a job.",
)

report = unheld.check(["src"], root="src", rules=[rule])
print(report)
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
src/billing.py:8: no-request-in-a-transaction: cancel calls notify -> client.post in the transaction held from line 6
    -> notify (src/billing.py:11)
    -> client.post (src/billing.py:13)
    fix: Send it after the block, or from a job.
no-request-in-a-transaction: held in 1 place, with 2 calls, 1 of them not followed
1 violation, 0 problems, 0 files skipped
```

`root` is the directory the files are imported from, or a list of them.

### From the command line

The same rule can live in `pyproject.toml`, for `unheld` to check:

```toml
[tool.unheld]
root = "src"

[[tool.unheld.rules]]
id = "no-request-in-a-transaction"
held = { name = "transaction", opened-by = ["*_session"] }
forbids = ["unheld.HTTP"]
fix = "Send it after the block, or from a job."
```

`paths` says what to check if it is not all of `root`. `--format json` and `--format github` print
for a program and for GitHub's annotations. It exits with 1 if it finds something, and 2 if the
settings are wrong.

### What is held

A name matches the last parts of what the code writes or imports, and can start or end with a `*`.

| `Held(...)` | Holds in |
| --- | --- |
| `opened_by=("*_session",)` | `with db.write_session():` |
| `opened_by=("*lock", "*_locks")` | `with self.lock:` and `with self.user_locks[id]:` |
| `opened_by=("transaction.atomic",)` | `with transaction.atomic():` and under `@transaction.atomic` |
| `passed_as=("session", "AsyncSession")` | functions with a parameter annotated `AsyncSession`, or named `session` with no annotation |

`released_by=("commit",)` ends it early: after `session.commit()`, the rest of the block may be slow.

### What a rule forbids

| `forbids` | Forbids |
| --- | --- |
| `asyncio.sleep`, `app.images.resize` | that function |
| `Cache.refresh`, `redis.Redis.get`, `*Client.send` | that method |
| `Mailer`, a class in your code | its async methods and its subclasses' |
| `Storage`, an abstract class in your code | its abstract async methods |
| `Storage.*` | all its methods and its subclasses', async or not |
| `Redis`, a class from a library | every call through it |
| `subprocess.Popen`, with its module | that, and creating one |
| `*Client` | every call through a class whose name ends in `Client` |
| `*unheld.HTTP` | requests made with aiohttp, httpx, httpx2 or requests |

`Redis` is any class of that name; `redis.Redis` is only the one from `redis`, however it is imported.

### What it follows

A call is followed through functions, methods, `super()`, constructors and the `with` blocks that
enter an object, if the class of the value is known. unheld takes it from:

- annotations: of parameters, variables, attributes and what a function returns
- what is built: `client = Client()` in a function, a module or a class, or as `self.client`
- what a function without an annotation returns: `def client(): return Client()`
- what a generic is given: an item of a `list[Client]`, a value of a `dict[str, Client]`, what
  `Repo[Client]().get()` returns if `get` is `-> T`, and aliases of these
- patterns: `case Client() as client`, and `case Ok(client)` of an `Ok[Client]`

A method called on a value may also be the one a subclass overrides it with, unless the value was
just built. An inherited method runs as the class it was called on: if `Note.delete()` comes from
`Base` and calls `self.remove()`, that is the one `Note` has, and not `Room`'s.

What the code imports from an installed package is read too, for its types: if `find()` of a package
is `-> Client`, `find().send()` is a call on a `Client`. Nothing in the package is checked, and what
its functions do is not followed: name those that are slow in the rule. unheld looks in the
environment it runs in, or in those that `packages` lists, as `packages=[".venv"]` in Python or
`pyproject.toml`. An empty list reads none.

An HTTP client is not held while it makes its own requests: `*_session` in `opened_by` does not mean
`with http_session() as client`, if the rule forbids the requests of what it opens. A name without a
`*` always counts.

### What runs while it is held

A function passed to a call counts as run if the call's result is awaited, returned or used.
It does not if the result is dropped or stored, since it then runs later:

```python
await retry(self.fetch)  # runs fetch
self.cancel = call_later(5, self.fetch)  # does not
on_commit(lambda: self.fetch())  # does not
Thread(target=self.fetch).start()  # does not, unless something joins it
```

### What a report holds

- `violations`: the calls that break a rule, with the file and line of each `step`.
- `problems`: what is wrong with the check itself, such as a rule that holds nothing, a name that
  is not defined, an exception that is no longer needed, or a wrong `root`.
- `skipped`: the files that do not parse.
- `coverage`: how much each rule looked at, and which of its names nothing matches.
- `missing`: the packages the code imports that are not installed. Calls on what they give may not
  be followed, so run unheld where they are, or it can find less than elsewhere.

`ok` is true if the first three are empty.

### Allowing a violation

`Rule(exceptions={"app.legacy.import_orders": "why"})` allows a function to break the rule, and
others to call it. An exception that is no longer needed is a problem.

To adopt a rule in code that already breaks it, set `baseline = "unheld-baseline.txt"` in
`pyproject.toml` and run `unheld --write-baseline`. Only new violations are then found, and those
you fix must leave the file. From Python, pass their `key` to `Report.accept`.

## Limitations

unheld does not evaluate conditions: a call counts even if a setting, an argument or an earlier check
keeps it from running there. Give the function an exception if so.

It does not see:

- a value whose type it cannot tell, such as an element of a plain `list`, or what a function returns
  if that depends on its arguments; `coverage` counts the calls made on one
- what a package says of its types in a compiled module, or what it makes while it runs
- a class that satisfies a `Protocol` without subclassing it
- files nested more deeply than Python itself allows, which it skips
- a task that a function starts and returns, such as `return create_task(self.sync())`, if the caller
  waits for it
- a function run right away by a call whose result is dropped, such as `each(items, self.save)`
- a thing held without a block or a decorator, such as by `lock.acquire()`

## License

MIT. unheld parses Python with [Ruff](https://github.com/astral-sh/ruff)'s parser.
