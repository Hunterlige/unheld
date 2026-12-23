# unheld

Finds slow calls made while something meant to be held briefly is held, such as an HTTP request
made inside a database transaction. It follows calls through functions, methods and imports, and
reads code without running it.

```python
import unheld

SESSION = unheld.Held(
    "database session",
    opened_by=("*_session",),              # async with db.write_session():
    passed_as=("session", "orm.Session"),  # a parameter's name, or its annotation
)

RULE = unheld.Rule(
    "no-slow-call-in-a-session",
    held=SESSION,
    forbids=("StripeClient", "*ServiceStub", "app.store.write", *unheld.HTTP),
    fix="Close the session, make the call, then write in a new session.",
    exceptions={"app.legacy.sync": "moves to the outbox next quarter"},
)

report = unheld.check(paths, root="src", rules=[RULE])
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

## Develop

```sh
uvx maturin build --release -o dist
cargo clippy --all-targets -- -D warnings
```

`crates/unheld` is the checker, `crates/unheld-python` its binding, and `python/unheld` the public
interface. The Ruff parser crates are pinned exactly, as any of their releases may change their API.
