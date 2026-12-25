import dataclasses
import os
import subprocess
import sys
from pathlib import Path

import pytest
import unheld

SESSION = unheld.Held(
    "session", opened_by=("*_session", "Session"), passed_as=("session", "orm.Session")
)
RULE = unheld.Rule(
    "no-slow-call",
    held=SESSION,
    forbids=("Mailer", "Payments", "*ApiClient", "Signer.sign", "app.store.write")
    + unheld.HTTP,
)
MAILER = """
class Mailer:
    async def send(self, to): ...
    def describe(self): ...
"""
PAYMENTS = """
import abc

class Payments(abc.ABC):
    @abc.abstractmethod
    async def charge(self, amount): ...

    async def charge_twice(self, amount):
        await self.charge(amount)

    async def history(self, db):
        return await db.scalars()
"""
HOLDS = """
def hold(session): ...

def hold_a_lock(lock):
    with lock: ...
"""
STORE = """
async def write(data): ...

class Signer:
    async def sign(self, url): ...
"""


@pytest.fixture
def report(tmp_path: Path):
    def check(app: str, *, rule: unheld.Rule = RULE, **others: str) -> unheld.Report:
        files = {
            "mailer.py": MAILER,
            "payments.py": PAYMENTS,
            "app/store.py": STORE,
            "holds.py": HOLDS,
            "app/main.py": app,
            **{f"{name}.py": source for name, source in others.items()},
        }
        for name, source in files.items():
            (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
            (tmp_path / name).write_text(source)
        return unheld.check(
            [tmp_path / name for name in files],
            root=tmp_path,
            rules=[rule],
            packages=(),
        )

    return check


def only(report: unheld.Report) -> unheld.Violation:
    [found] = report.findings
    assert isinstance(found, unheld.Violation)
    return found


@pytest.mark.parametrize(
    "app",
    [
        pytest.param(
            """
async def f(db, mailer: Mailer):
    async with db.write_session() as s:
        await mailer.send("a")
""",
            id="opened by a call",
        ),
        pytest.param(
            """
async def f(session, mailer: Mailer):
    await mailer.send("a")
""",
            id="handed over by name",
        ),
        pytest.param(
            """
async def f(s: orm.Session | None, mailer: Mailer):
    await mailer.send("a")
""",
            id="handed over by type",
        ),
        pytest.param(
            """
class Service:
    def __init__(self, mailer: Mailer):
        self._mailer = mailer

    async def f(self, session):
        await retry(self._mailer.send)
""",
            id="referenced through an attribute",
        ),
        pytest.param(
            """
async def f(session, payments: Payments):
    await payments.charge_twice(1)
""",
            id="through an abstract method",
        ),
        pytest.param(
            """
async def f(session, channel):
    users = api.UserApiClient(channel)
    await users.GetUser()
""",
            id="through a class from elsewhere",
        ),
        pytest.param(
            """
class Users:
    def __init__(self, channel):
        self._users = api.UserApiClient(channel)

    async def f(self, session):
        await self._users.GetUser()
""",
            id="through an attribute built in the class",
        ),
        pytest.param(
            """
import httpx

async def f(session):
    await httpx.get("u")
""",
            id="a module's function",
        ),
        pytest.param(
            """
from httpx import get as fetch

async def f(session):
    await fetch("u")
""",
            id="an imported function",
        ),
        pytest.param(
            """
from app import store

async def f(session):
    await store.write(b"")
""",
            id="a named function",
        ),
        pytest.param(
            """
async def f(session, signer: Signer):
    await signer.sign("u")
""",
            id="a named method",
        ),
        pytest.param(
            """
async def f(db, mailer: Mailer):
    async def notify():
        await mailer.send("a")

    async with db.write_session() as s:
        await notify()
""",
            id="through a nested function",
        ),
    ],
)
def test_a_forbidden_call_while_holding_is_found(report, app: str):
    assert only(report(app)).rule is RULE


@pytest.mark.parametrize(
    "app",
    [
        pytest.param(
            """
async def f(db, mailer: Mailer):
    async with db.write_session() as s:
        to = await s.scalar()
    await mailer.send(to)
""",
            id="after it is released",
        ),
        pytest.param(
            """
async def f(session, mailer: Mailer):
    return mailer.describe()
""",
            id="a method that is not async",
        ),
        pytest.param(
            """
async def f(session, payments: Payments):
    await payments.history(session)
""",
            id="a concrete method of an abstract class",
        ),
        pytest.param(
            """
async def f(make: Callable[[orm.Session], None], mailer: Mailer):
    await mailer.send("a")
""",
            id="only a callable takes it",
        ),
        pytest.param(
            """
import httpx

async def f(session):
    return httpx.URL("u")
""",
            id="a function of the module that is not named",
        ),
    ],
)
def test_other_calls_pass(report, app: str):
    assert report(app).ok


HANDED_ON = """
class Service:
    def __init__(self, mailer: Mailer):
        self.mailer = mailer

    async def send(self):
        await self.mailer.send("a")

    def send_now(self):
        asyncio.run(self.send())

    async def f(self, session, tasks):
        {body}
"""


@pytest.mark.parametrize(
    "body",
    [
        "await retry(self.send)",
        "await retry(self.send).within(5)",
        "return retry(self.send)",
        "await asyncio.gather(self.send(), self.send())",
        "send = self.send; await send()",
        "send = self.send if tasks else None; await send()",
        "task = asyncio.create_task(self.send()); await task",
        "self.task = asyncio.create_task(self.send()); await self.task",
        "task = asyncio.create_task(self.send()); await asyncio.wait_for(task, 5)",
        "tasks.append(asyncio.create_task(self.send())); await gather(*tasks)",
        "tasks = [asyncio.create_task(self.send())]; await asyncio.wait(tasks)",
        "tasks = [self.send() for _ in range(3)]; await asyncio.gather(*tasks)",
        "async with asyncio.TaskGroup() as group: group.create_task(self.send())",
        "async with timeout(self.send): pass",
        "log(await self.send())",
        "log(self.send_now())",
    ],
)
def test_a_function_handed_to_a_call_that_is_waited_for_runs(report, body: str):
    assert not report(HANDED_ON.format(body=body)).ok


@pytest.mark.parametrize(
    "body",
    [
        "call_later(5, self.send)",
        "call_later(5, partial(self.send, 1))",
        "call_later(5, callback=self.send_now)",
        "asyncio.create_task(self.send())",
        "self.on_unload(self.bus.listen_once(STOP, self.send))",
        "self.unsubscribe = call_later(5, self.send)",
        "self.tasks[1] = asyncio.create_task(self.send())",
        "timer = call_later(5, self.send); self.cancel = timer.cancel",
        "tasks.append(asyncio.create_task(self.send()))",
        "task = asyncio.create_task(self.send()); await self.other(1)",
        "self.device.on_event = self.send",
    ],
)
def test_a_function_handed_to_a_call_that_is_not_waited_for_does_not(report, body: str):
    assert report(HANDED_ON.format(body=body)).ok


@pytest.mark.parametrize(
    ("use", "runs"),
    [
        ("notify()", True),
        ("return notify", True),
        ("for each in [notify]: each()", True),
        ("bus.listen_once(STOP, notify)", False),
        ("pass", False),
    ],
)
def test_a_nested_function_runs_only_if_it_is_used(report, use: str, runs: bool):
    app = f"""
import requests

def f(session, bus):
    def notify():
        requests.get("u")

    {use}
"""
    assert report(app).ok is not runs


def test_a_function_that_is_not_async_uses_what_its_calls_return(report):
    app = """
class Service:
    def __init__(self, signer: Signer):
        self.signer = signer

    def f(self, session, pool):
        signed = pool.map(self.signer.sign, [1])
        return list(signed)
"""
    assert not report(app).ok


@pytest.mark.parametrize(
    "body",
    [
        "not x.data.send",
        "x.data.send.version",
        "x.data.send == 1",
        "1 if x.data.send else 2",
    ],
)
def test_reading_a_value_does_not_call_a_method_of_the_same_name(report, body: str):
    clients = """
class Clients:
    data: Mailer
"""
    app = f"""
async def f(session, x):
    return {body}
"""
    assert report(app, clients=clients).ok


def test_reading_a_property_runs_it(report):
    app = """
import requests

class Service:
    @property
    def version(self):
        return requests.get("u")

    def f(self, session):
        return not self.version
"""
    assert not report(app).ok


def test_an_untyped_attribute_takes_its_type_from_other_classes_unless_its_own_sets_it(
    report,
):
    clients = """
class Clients:
    users: api.UserApiClient
"""
    app = """
class Users:
    {body}
    async def f(self, session):
        await self.users.GetUser()
"""
    assert not report(app.format(body=""), clients=clients).ok
    set_here = "def __init__(self, x): self.users = make(x)"
    assert report(app.format(body=set_here), clients=clients).ok


def test_a_violation_says_where_and_through_what(report, tmp_path: Path):
    app = """
from app.notify import notify

class Service:
    async def f(self, db):
        async with db.write_session() as s:
            await s.flush()
            await notify(self.mailer)
"""
    notify = """
async def notify(mailer: Mailer):
    await mailer.send("a")
"""
    found = only(report(app, **{"app/notify": notify}))

    assert found == unheld.Violation(
        rule=RULE,
        path=tmp_path / "app/main.py",
        line=8,
        module="app.main",
        function="Service.f",
        call="notify",
        held_from=6,
        steps=(
            unheld.Step("notify", tmp_path / "app/notify.py", 2),
            unheld.Step("Mailer.send", tmp_path / "mailer.py", 3),
        ),
    )
    assert found.via == ("notify", "Mailer.send")
    assert found.qualname == "app.main.Service.f"
    assert str(found).endswith(
        "main.py:8: no-slow-call: Service.f calls notify -> Mailer.send "
        "in the session held from line 6"
    )


def test_an_exception_covers_the_function_and_its_callers(report):
    app = """
async def f(session, mailer: Mailer):
    await mailer.send("a")

async def g(session):
    await f(session, None)
"""
    assert len(report(app).findings) == 2
    assert report(
        app, rule=dataclasses.replace(RULE, exceptions={"app.main.f": "why"})
    ).ok


@pytest.mark.parametrize(
    ("app", "is_defined"),
    [("async def f(session): ...", True), ("async def other(): ...", False)],
)
def test_an_exception_with_nothing_to_except_is_found(
    report, app: str, is_defined: bool
):
    rule = dataclasses.replace(RULE, exceptions={"app.main.f": "why"})
    assert report(app, rule=rule).findings == (
        unheld.StaleException(rule, "app.main.f", is_defined),
    )


@pytest.mark.parametrize("name", ["app.store.gone", "Signer.gone"])
def test_a_name_the_code_does_not_define_is_found(report, name: str):
    rule = dataclasses.replace(RULE, forbids=(name,))
    assert report("", rule=rule).findings == (unheld.UnknownName(rule, name),)


@pytest.mark.parametrize(
    "name", ["", "*", "a*b", "httpx", "httpx.*", "pkg.*Client", "Client()", "a..b"]
)
def test_a_name_that_cannot_be_matched_is_refused(report, name: str):
    with pytest.raises(ValueError):
        report("", rule=dataclasses.replace(RULE, forbids=(name,)))


def test_a_file_that_does_not_parse_is_reported(report, tmp_path: Path):
    found = report("def f(:")
    assert [skipped.path for skipped in found.skipped] == [tmp_path / "app/main.py"]
    assert not found.ok


def test_a_missing_file_is_an_error(tmp_path: Path):
    with pytest.raises(OSError):
        unheld.check([tmp_path / "gone.py"], root=tmp_path, rules=[RULE])


def test_rules_are_checked_together_and_kept_apart(report, tmp_path: Path):
    lock = unheld.Rule("lock", unheld.Held("lock", opened_by=("*_lock",)), ("Mailer",))
    report("""
async def f(db, mailer: Mailer):
    async with db.row_lock():
        await mailer.send("a")
""")
    paths = sorted(tmp_path.rglob("*.py"))
    [found] = unheld.check(paths, root=tmp_path, rules=[RULE, lock]).violations
    assert found.rule is lock


@pytest.mark.parametrize(
    "opened",
    [
        "async with db.row_lock()",
        "async with self.lock",
        "async with lock",
        "with db.row_lock()",
        "with self.lock",
        "with open(path), self.lock as held",
    ],
)
def test_a_block_holds_what_it_opens(report, opened: str):
    lock = unheld.Rule("lock", unheld.Held("lock", opened_by=("*lock",)), unheld.HTTP)
    app = f"""
import requests

class Service:
    async def f(self, db, lock, path):
        {opened}:
            self.fetch()
        self.fetch()

    def fetch(self):
        requests.get("a")
"""
    found = only(report(app, rule=lock))
    assert (found.line, found.held_from, found.via) == (
        7,
        6,
        ("Service.fetch", "requests.get"),
    )


def test_a_block_that_opens_something_else_holds_nothing(report):
    lock = unheld.Rule("lock", unheld.Held("lock", opened_by=("*lock",)), unheld.HTTP)
    app = """
import requests

def f(lock):
    with lock.reader, open("a"), closing(lock):
        requests.get("a")
"""
    assert report(app, rule=lock).ok


def test_a_type_argument_of_a_base_is_not_a_base(report):
    app = """
class Parcel(Box[Mailer]):
    async def send(self, to): ...

async def f(session, parcel: Parcel):
    await parcel.send("a")
"""
    assert report(app).ok


@pytest.mark.parametrize("base", ["Boxed[int]", "mailer.Boxed[int]"])
def test_a_generic_base_is_followed(report, base: str):
    app = f"""
class Loud({base}): ...

async def f(session, loud: Loud):
    await loud.send("a")
"""
    boxed = "class Boxed[T](Mailer): ..."
    assert only(report(app, boxed=boxed)).call == "loud.send"


IN_A_TRANSACTION = """
import time
from functools import partial

def slow():
    time.sleep(1)

def f(db, on_commit, pool):
    with db.write_session():
        {body}
"""


@pytest.fixture
def body(report):
    rule = dataclasses.replace(RULE, forbids=("time.sleep",))

    def check(body: str) -> unheld.Report:
        return report(IN_A_TRANSACTION.format(body=body), rule=rule)

    return check


@pytest.mark.parametrize(
    "deferred",
    [
        "on_commit(lambda: slow())",
        "on_commit(lambda: time.sleep(1))",
        "cb = lambda: slow(); on_commit(cb)",
        "cb = slow; on_commit(cb)",
        "cb = partial(slow, 1); on_commit(cb)",
        "slow.delay()",
        "result = slow.apply_async()",
        "name = slow.__name__",
        "slow is None",
        "t = Thread(target=slow); t.start()",
        "t = Thread(target=slow); t.start(); return t",
        "future = pool.submit(slow); future.add_done_callback(print)",
        "return queue.enqueue(slow)",
        "t = Thread(target=slow); t.start(); return t is None",
        "t = Thread(target=slow); t.start(); return t.is_alive()",
        "return Task(run=slow)",
    ],
)
def test_what_runs_later_is_not_run_while_held(body, deferred: str):
    assert body(deferred).ok


@pytest.mark.parametrize(
    "run",
    [
        "return retry(lambda: slow())",
        "cb = lambda: slow(); cb()",
        "pool = lambda: slow(); pool()",
        "cb = slow; cb()",
        "cb = partial(slow, 1); cb()",
        "t = Thread(target=slow); t.start(); t.join()",
        "future = pool.submit(slow); future.result()",
        "result = retry(slow); return list(result)",
        "on_commit(slow())",
    ],
)
def test_what_is_run_or_waited_for_runs_while_held(body, run: str):
    assert not body(run).ok


def test_a_coroutine_handed_to_a_task_nothing_waits_for_runs_later(report):
    app = """
import asyncio, httpx

async def f(session, client: httpx.AsyncClient):
    {body}
"""
    assert report(app.format(body="asyncio.create_task(client.get(1))")).ok
    waited = "task = asyncio.create_task(client.get(1)); await task"
    assert not report(app.format(body=waited)).ok


@pytest.mark.parametrize(
    "annotation",
    ["dict[str, Mailer]", "list[Mailer]", "Callable[[Mailer], None]"],
)
def test_a_container_is_not_what_it_contains(report, annotation: str):
    assert report(f"async def f(session, x: {annotation}): x.send(1)").ok


@pytest.mark.parametrize(
    "annotation",
    [
        "Mailer | None",
        "Optional[Mailer]",
        "Union[None, Mailer]",
        "Annotated[Mailer, Depends(make)]",
        "'Mailer | None'",
        "'Optional[Mailer]'",
    ],
)
def test_a_value_that_may_be_of_a_class_is(report, annotation: str):
    assert not report(f"async def f(session, x: {annotation}): x.send(1)").ok


def test_a_factory_of_the_held_thing_is_not_it(report):
    app = """
async def f(make: sessionmaker[orm.Session], mailer: Mailer):
    await mailer.send(1)
"""
    assert report(app).ok


def test_a_bare_final_says_nothing_of_the_type(report):
    app = """
async def f(session):
    client: Final = api.UserApiClient()
    await client.GetUser()
"""
    assert not report(app).ok


def test_only_the_method_that_runs_is_followed(report):
    app = """
import requests

class Base:
    def go(self): requests.get("u")

class Quiet(Base):
    def go(self): ...

class Loud(Base): ...

def f(session, one: {cls}):
    one.go()
"""
    assert report(app.format(cls="Quiet")).ok
    assert not report(app.format(cls="Loud")).ok
    assert not report(app.format(cls="Base")).ok


def test_an_override_of_an_abstract_method_is_forbidden_too(report):
    app = """
from payments import Payments

class Fake(Payments):
    async def charge(self, amount): ...

async def f(session, fake: Fake):
    await fake.charge(1)
"""
    assert only(report(app)).call == "fake.charge"


def test_two_classes_of_one_name_are_told_apart(report):
    others = {
        "loud": "import requests\nclass Conn:\n    def go(self): requests.get(1)",
        "quiet": "class Conn:\n    def go(self): ...",
        "again": "from quiet import Conn",
    }
    app = "from {module} import Conn\ndef f(session, conn: Conn): conn.go()"
    assert report(app.format(module="quiet"), **others).ok
    assert report(app.format(module="again"), **others).ok
    assert not report(app.format(module="loud"), **others).ok


def test_a_class_of_the_same_name_does_not_hide_a_library_one(report):
    rule = dataclasses.replace(RULE, forbids=("Redis",))
    app = "from redis import Redis\ndef f(session, r: Redis): r.get(1)"
    other = "class Redis:\n    async def go(self): ..."
    assert only(report(app, rule=rule, other=other)).call == "r.get"


@pytest.mark.parametrize(
    "imports",
    [
        "from app.pkg import Client",
        "from app.pkg.client import Client",
        "from .pkg import Client",
        "import app.pkg.client\nClient = app.pkg.client.Client",
        "if TYPE_CHECKING:\n    from app.pkg import Client",
        "try:\n    from app.pkg import Client\nexcept ImportError: ...",
        "from app.star import *",
    ],
)
def test_a_class_is_followed_through_imports(report, imports: str):
    others = {
        "app/pkg/__init__": "from .client import Client",
        "app/pkg/client": "import requests\nclass Client:\n"
        "    def go(self): requests.get(1)",
        "app/star": "from app.pkg import Client",
    }
    app = f"{imports}\ndef f(session, client: Client): client.go()"
    assert only(report(app, **others)).via == ("Client.go", "requests.get")


@pytest.mark.parametrize("function", ["helper", "deep"])
def test_an_exception_on_a_helper_covers_its_callers(report, function: str):
    app = """
import requests

def f(session): helper()
def helper(): deep()
def deep(): requests.get("u")
"""
    exceptions = {f"app.main.{function}": "why"}
    assert not report(app).ok
    assert report(app, rule=dataclasses.replace(RULE, exceptions=exceptions)).ok


def test_an_exception_on_a_helper_nothing_calls_while_holding_is_stale(report):
    app = """
import requests

def f(session): ...
def helper(): requests.get("u")
"""
    rule = dataclasses.replace(RULE, exceptions={"app.main.helper": "why"})
    assert report(app, rule=rule).problems == (
        unheld.StaleException(rule, "app.main.helper", True),
    )


def test_a_function_a_rule_names_can_be_excepted(report):
    rule = dataclasses.replace(RULE, exceptions={"app.store.write": "why"})
    app = "from app.store import write\nasync def f(session): await write(1)"
    assert report(app, rule=rule).ok


@pytest.mark.parametrize(
    ("name", "app"),
    [
        ("redis.Redis.get", "from redis import Redis\ndef f(session, r: Redis): r.get(1)"),
        ("Redis.get", "import redis\ndef f(session): redis.Redis().get(1)"),
        ("redis.Redis", "import redis\ndef f(session, r: redis.Redis): r.get(1)"),
        ("redis.Redis.*", "import redis\ndef f(session, r: redis.Redis): r.get(1)"),
        ("*Redis.get", "import redis\ndef f(session, r: redis.MyRedis): r.get(1)"),
        ("Redis.get", ("import redis\nclass R(redis.Redis): ...\n"
         "def f(session, r: R): r.get(1)")),
        ("subprocess.Popen", "import subprocess\ndef f(session): subprocess.Popen(1)"),
        ("subprocess.Popen", "from subprocess import Popen\ndef f(session): Popen(1)"),
        ("stripe.Charge.create", "import stripe\ndef f(session): stripe.Charge.create()"),
        ("PIL.Image.open", "from PIL import Image\ndef f(session): Image.open(1)"),
        ("urllib.request.urlopen",
         "import urllib.request\ndef f(session): urllib.request.urlopen(1)"),
        ("Local.*", ("class Local:\n    def go(self): ...\n"
         "def f(session, x: Local): x.go()")),
        ("app.main.Local.go", ("class Local:\n    def go(self): ...\n"
         "def f(session, x: Local): x.go()")),
        ("Local.go", ("class Base:\n    def go(self): ...\nclass Local(Base): ...\n"
         "def f(session, x: Local): x.go()")),
        ("app.again.write", "from app.again import write\ndef f(session): write(1)"),
    ],
)  # fmt: skip
def test_a_name_finds_the_call_it_stands_for(report, name: str, app: str):
    rule = dataclasses.replace(RULE, forbids=(name,))
    again = {"app/again": "from app.store import write"}
    assert only(report(app, rule=rule, **again))


@pytest.mark.parametrize(
    ("name", "app"),
    [
        ("redis.Redis.get", "from redis import Redis\ndef f(session, r: Redis): r.set(1)"),
        ("redis.Redis.get", "from other import Redis\ndef f(session, r: Redis): r.get(1)"),
        ("redis.Redis.*", "import redis\ndef f(session): redis.Redis()"),
        ("Local.go", ("class Base:\n    def go(self): ...\nclass Local(Base): ...\n"
         "def f(session, x: Base): x.go()")),
    ],
)  # fmt: skip
def test_a_name_finds_no_other_call(report, name: str, app: str):
    assert not report(app, rule=dataclasses.replace(RULE, forbids=(name,))).violations


@pytest.mark.parametrize(
    "call",
    [
        "httpx.Client().get(1)",
        "requests.Session().post(1)",
        "httpx.AsyncClient().stream(1)",
    ],
)
def test_http_covers_clients_and_sessions(report, call: str):
    assert not report(f"import httpx, requests\ndef f(session): {call}").ok


def test_http_is_only_requests(report):
    app = """
import httpx

async def f(session, client: httpx.AsyncClient):
    client.headers.copy()
    client.cookies.clear()
    await client.aclose()
"""
    assert report(app).ok


def opens(names: tuple[str, ...], **options: tuple[str, ...]) -> unheld.Rule:
    held = unheld.Held("transaction", opened_by=names, **options)
    return unheld.Rule("r", held, ("time.sleep",))


@pytest.mark.parametrize(
    ("name", "opened"),
    [
        ("transaction.atomic", "with transaction.atomic()"),
        ("transaction.atomic", "with atomic()"),
        ("django.db.transaction.atomic", "with transaction.atomic()"),
        ("*_lock.get", "with self.my_lock.get()"),
        ("*locks", "with self.locks[key]"),
        ("Semaphore", "async with await Semaphore(1)"),
        ("atomic", "with outbox(transaction.atomic(), flush=False)"),
        ("atomic", "with transaction.atomic() if key else nullcontext()"),
    ],
)
def test_a_block_opens_what_it_is_written_as(report, name: str, opened: str):
    app = f"""
import time
from django.db import transaction
from django.db.transaction import atomic

async def f(self, key):
    {opened}:
        time.sleep(1)
"""
    assert only(report(app, rule=opens((name,)))).held_from == 7


@pytest.mark.parametrize("decorator", ["transaction.atomic", "transaction.atomic()"])
def test_a_decorator_holds_for_the_whole_function(report, decorator: str):
    app = f"""
import time

@{decorator}
def f():
    time.sleep(1)
"""
    assert only(report(app, rule=opens(("transaction.atomic",)))).held_from == 4


@pytest.mark.parametrize("name", ["*Session", "Session", "orm.Session", "*_session"])
def test_what_is_passed_can_be_a_glob(report, name: str):
    app = """
import time

def f(s: orm.Session): time.sleep(1)
def g(db_session): time.sleep(1)
"""
    rule = unheld.Rule("r", unheld.Held("s", passed_as=(name,)), ("time.sleep",))
    assert only(report(app, rule=rule))


@pytest.mark.parametrize(
    ("body", "is_held"),
    [
        ("s.commit(); time.sleep(1)", False),
        ("s.db.commit(); time.sleep(1)", False),
        ("time.sleep(1); s.commit()", True),
        ("other.commit(); time.sleep(1)", True),
        ("s.flush(); time.sleep(1)", True),
        ("[s.commit() for _ in s]; time.sleep(1)", True),
    ],
)
def test_a_release_ends_what_is_held(report, body: str, is_held: bool):
    rule = opens(("begin",), passed_as=("s",), released_by=("commit",))
    block = f"import time\ndef f(db, other):\n    with db.begin() as s:\n        {body}"
    handed = f"import time\ndef f(s, other):\n    {body}"
    assert report(block, rule=rule).ok is not is_held
    assert report(handed, rule=rule).ok is not is_held


def test_a_call_in_nested_blocks_is_found_once(report):
    app = """
import time

def f():
    with atomic():
        with atomic():
            time.sleep(1)
"""
    assert only(report(app, rule=opens(("atomic",)))).held_from == 5


def test_a_rule_that_checks_nothing_is_found(report):
    rule = opens(("atomik",))
    found = report("def f(): ...", rule=rule)
    assert found.problems == (unheld.NothingHeld(rule),)
    assert not found.ok


def test_a_class_with_no_async_method_is_found(report):
    rule = dataclasses.replace(RULE, forbids=("Local",))
    found = report("class Local:\n    def go(self): ...", rule=rule)
    assert found.problems == (unheld.UnknownName(rule, "Local", is_defined=True),)
    assert "Local.*" in str(found)


@pytest.mark.parametrize(
    "rule",
    [
        unheld.Rule("r", unheld.Held("s"), ("time.sleep",)),
        unheld.Rule("r", unheld.Held("s", opened_by=("a",)), ()),
        unheld.Rule("r", unheld.Held("s", opened_by=("a()",)), ("time.sleep",)),
        unheld.Rule("r", unheld.Held("s", ("a",), (), ("s.commit",)), ("time.sleep",)),
    ],
)
def test_a_rule_that_cannot_mean_anything_is_refused(report, rule: unheld.Rule):
    with pytest.raises(ValueError, match="^r: "):
        report("", rule=rule)


def test_a_string_in_place_of_a_tuple_is_refused():
    with pytest.raises(TypeError, match="opened_by"):
        unheld.Held("s", opened_by="atomic")  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="unpack"):
        unheld.Rule("r", SESSION, (unheld.HTTP, "Mailer"))  # type: ignore[arg-type]


def test_nothing_to_check_is_refused(tmp_path: Path):
    with pytest.raises(ValueError, match="no files"):
        unheld.check([], root=tmp_path, rules=[RULE])
    (tmp_path / "a.py").write_text("")
    with pytest.raises(ValueError, match="no rules"):
        unheld.check([tmp_path / "a.py"], root=tmp_path, rules=[])
    with pytest.raises(ValueError, match="two rules"):
        unheld.check([tmp_path / "a.py"], root=tmp_path, rules=[RULE, RULE])


def test_coverage_says_what_a_rule_looked_at(report):
    app = """
def f(session, mailer: Mailer, x):
    mailer.describe()
    x.go()
"""
    rule = dataclasses.replace(RULE, forbids=("Mailer", "Mailr", "requests.gett"))
    [covered] = report(app, rule=rule).coverage
    assert (covered.held, covered.calls, covered.unresolved) == (2, 2, 1)
    assert covered.unmatched == (
        "Mailr",
        "requests.gett",
        "*_session",
        "Session",
        "orm.Session",
    )
    assert "Mailr" in str(covered)


PACKAGE = {
    "src/app/__init__.py": "",
    "src/app/slow.py": "import time\ndef slow(): time.sleep(1)",
    "src/app/main.py": "from app.slow import slow\ndef f():\n    with atomic(): slow()",
}


@pytest.fixture
def package(tmp_path: Path) -> Path:
    for name, source in PACKAGE.items():
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_text(source)
    return tmp_path


@pytest.mark.parametrize("root", ["", "src/app"])
def test_a_wrong_root_is_found(package: Path, root: str):
    rules = [opens(("atomic",))]
    right = unheld.check([package], root=package / "src", rules=rules)
    assert [type(found) for found in right.findings] == [unheld.Violation]
    [problem] = unheld.check([package], root=package / root, rules=rules).problems
    assert isinstance(problem, unheld.WrongRoot)
    assert problem.suggested.resolve() == (package / "src").resolve()


def test_files_can_have_several_roots(package: Path):
    (package / "lib").mkdir()
    (package / "lib/use.py").write_text(
        "from app.slow import slow\ndef g():\n    with atomic(): slow()"
    )
    roots = [package / "src", package / "lib"]
    report = unheld.check([package], root=roots, rules=[opens(("atomic",))])
    assert [found.qualname for found in report.violations] == ["use.g", "app.main.f"]


def test_a_report_reads_as_text(report, tmp_path: Path):
    rule = dataclasses.replace(RULE, fix="Send it after.")
    app = """
from mailer import Mailer

async def f(session, mailer: Mailer): await mailer.send(1)
async def g(session, mailer: Mailer): await mailer.send(2)
"""
    text = str(report(app, rule=rule, bad="def f(:"))
    assert (
        f"no-slow-call: 2 calls end in Mailer.send ({tmp_path / 'mailer.py'}:3)" in text
    )
    assert text.count("fix: Send it after.") == 1
    assert f"{tmp_path / 'bad.py'}:1: skipped: " in text
    assert text.endswith("2 violations, 0 problems, 1 file skipped")


def test_accepted_violations_can_only_shrink(report):
    app = """
async def f(session, mailer: Mailer):
    await mailer.send("a")
    await mailer.send("b")
"""
    found = report(app)
    keys = [one.key for one in found.violations]
    assert keys == ["no-slow-call: app.main.f calls mailer.send"] * 2
    assert found.accept(keys).ok
    assert len(found.accept(keys[:1]).violations) == 1
    assert found.accept([*keys, keys[0]]).problems == (unheld.StaleAcceptance(keys[0]),)


def test_findings_can_be_hashed(report):
    found = report("async def f(session, mailer: Mailer): await mailer.send(1)")
    assert len({*found.findings, *found.findings}) == 1


def test_modules_that_import_everything_from_each_other(report):
    names = [f"m{index}" for index in range(8)]
    stars = "\n".join(f"from {name} import *" for name in names)
    others = dict.fromkeys(names, stars)
    app = "from m0 import Gone\ndef f(session, x: Gone): x.go()"
    assert report(app, **others).ok


def test_a_package_named_like_a_library_does_not_make_the_root_wrong(package: Path):
    (package / "src/app/graphql").mkdir()
    (package / "src/app/graphql/__init__.py").write_text("")
    (package / "src/app/graphql/error.py").write_text("")
    for index in range(5):
        (package / f"src/app/use{index}.py").write_text("import graphql.error")
    rules = [opens(("atomic",))]
    assert not unheld.check([package], root=package / "src", rules=rules).problems


def test_a_parameter_that_keeps_a_name_keeps_its_type(report):
    app = """
async def f(session, jobs):
    mailer = Mailer()
    await run(lambda mailer=mailer: mailer.send(1))
"""
    assert not report(app).ok


def test_the_order_of_the_files_changes_nothing(package: Path):
    (package / "src/app/other.py").write_text(
        "import time\ndef other(): time.sleep(1)\ndef go(f): ..."
    )
    (package / "src/app/both.py").write_text(
        "from app.slow import slow\nfrom app.other import other\n"
        "def both(): slow(); other()\ndef h():\n    with atomic(): both()"
    )
    files = sorted((package / "src").rglob("*.py"))
    reports = [
        unheld.check(paths, root=package / "src", rules=[opens(("atomic",))])
        for paths in (files, files[::-1], files + files)
    ]
    assert len(reports[0].violations) == 2
    assert len({str(report) for report in reports}) == 1


NESTED = {
    "brackets": lambda n: "(" * n + "1" + ")" * n,
    "lists": lambda n: "[" * n + "]" * n,
    "operators": lambda n: "+".join("a" * n),
    "signs": lambda n: "-" * n + "1",
    "attributes": lambda n: "a" + ".b" * n,
    "calls": lambda n: "a" + "()" * n,
    "lambdas": lambda n: "lambda:" * n + "1",
    "choices": lambda n: "a if a else " * n + "a",
}


@pytest.mark.parametrize("nested", NESTED.values(), ids=NESTED)
def test_code_nested_too_deeply_is_skipped(report, nested):
    found = report(f"x = {nested(60_000)}\ndef f(session): ...")
    [skipped] = found.skipped
    assert (skipped.path.name, skipped.reason) == ("main.py", "nested too deeply")


@pytest.mark.parametrize("nested", NESTED.values(), ids=NESTED)
def test_code_nested_as_python_allows_is_read(report, nested):
    assert not report(f"x = {nested(190)}\n" * 100 + "def f(session): ...").skipped


def test_a_quoted_annotation_nested_too_deeply_says_nothing(report):
    nested = "list[" * 60_000 + "int" + "]" * 60_000
    assert not report(f"def f(session, x: '{nested}'): x.go()").skipped


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_it_works_in_a_forked_process(package: Path):
    # In a process of its own, since a hang must not outlive the test.
    code = """
import os, signal, sys, unheld
rule = unheld.Rule("r", unheld.Held("s", passed_as=("session",)), ("time.sleep",))
check = lambda: unheld.check([sys.argv[1]], root=sys.argv[1], rules=[rule])
check()
child = os.fork()
if child == 0:
    signal.alarm(10)
    check()
    os._exit(0)
sys.exit(os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]))
"""
    command = [sys.executable, "-c", code, str(package)]
    assert subprocess.run(command, check=False).returncode == 0


CLIENTS = """
import requests
from typing import Self
from contextlib import contextmanager

class Client:
    def __init__(self, url=None): ...
    def go(self): requests.get("u")
    def same(self) -> Self: ...
    def itself(self): return self
    @classmethod
    def make(cls): return cls()
    @staticmethod
    def now(): requests.get("u")
    @property
    def inner(self): return Client()

class Slow:
    def __init__(self): requests.get("u")

class Sub(Slow): ...

class Entered:
    def __enter__(self): requests.get("u")
    async def __aexit__(self, *args): requests.get("u")

class Pool:
    def __enter__(self) -> Client: ...
    def __exit__(self, *args): ...

class Holder:
    client = Client()

    def __init__(self, client):
        made = make()
        self.made = made
        self.other = self._build()

    def _build(self): return Client()

def make() -> Client: ...
def infer(): return Client()
def chain(): return infer()
async def later() -> Client: ...
@contextmanager
def opened():
    client = Client()
    yield client
@contextmanager
def typed() -> Iterator[Client]: ...
def maybe() -> Client | None: ...

client = Client()
made = chain()
annotated: Client = build()
lazy = None

def get_lazy():
    global lazy
    if lazy is None:
        lazy = Client()
    return lazy
"""


@pytest.mark.parametrize(
    "body",
    [
        "make().go()",
        "c = make(); c.go()",
        "c = infer(); c.go()",
        "c = chain(); c.go()",
        "c = await later(); c.go()",
        "(await later()).go()",
        "c = maybe(); c.go()",
        "with opened() as c: c.go()",
        "with typed() as c: c.go()",
        "with Pool() as c: c.go()",
        "Client().go()",
        "make().same().go()",
        "make().itself().go()",
        "make().inner.go()",
        "Client.make().go()",
        "Client.now()",
        "Slow()",
        "Sub()",
        "clients.Slow()",
        "client.go()",
        "made.go()",
        "annotated.go()",
        "clients.client.go()",
        "clients.make().go()",
        "get_lazy().go()",
        "c = client; c.go()",
        "c = client; d = c; d.go()",
        "Holder(1).client.go()",
        "Holder(1).made.go()",
        "Holder(1).other.go()",
        "c = Holder(1).other; c.go()",
        "c = None or client; c.go()",
        "(client if session else None).go()",
        "if c := make(): c.go()",
        "with Entered(): ...",
        "async with Entered(): ...",
    ],
)
def test_the_type_of_a_value_is_followed(report, body: str):
    app = f"import clients\nfrom clients import *\nfrom clients import {NAMES}\n"
    app += f"async def f(session):\n    {body}"
    assert not report(app, clients=CLIENTS).ok


NAMES = "Client, Slow, Sub, Entered, Pool, Holder, make, infer, chain, later, opened, typed, maybe"
NAMES += ", client, made, annotated, get_lazy"


@pytest.mark.parametrize(
    "body",
    [
        "client = other(); client.go()",
        "for client in others: client.go()",
        "Client()",
        "make()",
        "Pool()",
        "c = Holder; c.go()",
    ],
)
def test_a_value_of_another_type_is_not(report, body: str):
    app = f"from clients import {NAMES}\nasync def f(session):\n    {body}"
    assert report(app, clients=CLIENTS).ok


def test_super_runs_only_what_is_above(report):
    app = """
import requests

class Base:
    def go(self): {base}
class Loud(Base):
    def go(self): requests.get("u")
class Quiet(Base):
    def go(self): ...
    def f(self, session): super().go()
"""
    assert report(app.format(base="...")).ok
    assert only(report(app.format(base="requests.get(1)"))).call == "super().go"


def test_what_a_with_opens_next_is_opened_while_held(report):
    app = """
import requests

class Synced:
    def __enter__(self): requests.get("u")

def f():
    with {items}: ...
"""
    rule = dataclasses.replace(opens(("atomic",)), forbids=unheld.HTTP)
    assert report(app.format(items="Synced(), atomic()"), rule=rule).ok
    assert only(report(app.format(items="atomic(), Synced()"), rule=rule)).line == 8


def test_a_method_a_subclass_has_from_a_mixin_is_followed(report):
    app = """
import requests

class Integration: ...
class Trees:
    def trees(self): requests.get("u")
class GitHub(Integration, Trees): ...
class Other: ...

def f(session, one: {cls}): one.trees()
"""
    assert not report(app.format(cls="Integration")).ok
    assert report(app.format(cls="Other")).ok


def test_a_task_that_is_only_looked_at_is_not_waited_for(report):
    app = """
import asyncio, requests

class Flusher:
    async def flush(self): requests.get("u")

    def start(self, session):
        task = self.task
        if task is None or task.done():
            self.task = asyncio.create_task(self.flush())
"""
    assert report(app).ok


def test_calling_an_object_runs_its_call(report):
    app = """
import requests

class Scorer:
    def __call__(self): requests.get("u")
    def run(self, session): self()

class Owner:
    def __init__(self): self.scorer = Scorer()
    def f(self, session): self.scorer()

def g(session): Scorer()
"""
    assert [found.call for found in report(app).violations] == ["self", "self.scorer"]


def test_a_variable_named_like_a_class_is_not_one(report):
    others = {
        "tables": "import requests\nclass Table:\n    def go(self): requests.get(1)\n"
        "Things = Table()\nOthers = unknown()",
    }
    app = "from tables import Things, Others\ndef f(session): {}.go()"
    assert not report(app.format("Things"), **others).ok
    [covered] = report(app.format("Others"), **others).coverage
    assert (covered.calls, covered.unresolved) == (1, 1)


SLOW = """
import asyncio, requests
from contextlib import contextmanager
from typing import TypeVar
T = TypeVar("T")
class Quick:
    def __init__(self, *a): ...
    def go(self): ...
class Slow:
    def go(self): requests.get("u")
class Asks:
    def __init__(self): requests.get("u")
class Called:
    def __call__(self): requests.get("u")
class Synced:
    def __enter__(self): requests.get("u")
    def __exit__(self, *a): requests.get("u")
class Raw:
    def __init__(self, raw): self.raw = raw
    def go(self): requests.get("u")
    def __enter__(self): return self.raw
class Typed(Slow):
    def __enter__(self: T) -> T: return self
class Outer:
    class Inner(Asks): ...
    class Quick(Slow): ...
class Query:
    def where(self): return self
    @classmethod
    def new(cls): return cls()
class Local(Query):
    def run(self): ...
class Remote(Query):
    def run(self): requests.get("u")
class Louder(Quick):
    def go(self): requests.get("u")
class Property:
    @property
    def x(self): return 1
    @x.setter
    def x(self, v): requests.get("u")
class Makes:
    kind = Called
    asks = Asks
    def make(self) -> Slow: ...
class Mixin(Asks): ...
class QuietAsks(Asks):
    def __init__(self): ...
class First(QuietAsks, Mixin): ...
class FirstGo(Quick, Slow): ...
@contextmanager
def opened(): yield Synced()
@contextmanager
def opened_slow(): yield Slow()
client = Slow()
either = None or Slow()
a = b = Slow()
def make(): return Slow()
def g1(): return make()
def g2(): return g1()
def g3(): return g2()
def g4(): return g3()
def g5(): return g4()
async def slow(): requests.get("u")
async def spawn(name, coroutine):
    task = asyncio.create_task(coroutine)
    return name, task
async def run(name, coroutine):
    task = asyncio.create_task(coroutine)
    return await task
def start(): return asyncio.get_running_loop().create_task(slow())
"""


@pytest.mark.parametrize(
    "body",
    [
        "Outer.Inner()",
        "Remote().where().run()",
        "Remote.new().run()",
        "k = Asks; k()",
        "Makes().asks()",
        "class Local(Asks): ...\n    Local()",
        "with Typed() as c: c.go()",
        "with opened_slow() as c: c.go()",
        "cm = opened_slow()\n    with cm as c: c.go()",
        "x = y = Slow(); y.go()",
        "a.go()",
        "either.go()",
        "g5().go()",
        "def make(): return Slow()\n    make().go()",
        "from slow import client as mine\n    mine.go()",
        "await run(1, slow())",
        "t = asyncio.create_task(slow())\n    if (await t).ok: ...",
        "t = asyncio.create_task(slow())\n    return (await t).data.items",
        "t = asyncio.create_task(slow())\n    if (await asyncio.wait_for(t, 3)).status == 200: ...",
        "Louder().go()",
    ],
)
def test_what_a_name_stands_for_is_followed(report, body: str):
    app = f"from slow import *\nimport asyncio\nasync def f(session):\n    {body}"
    [found] = report(app, slow=SLOW).violations
    assert found.function == "f"


@pytest.mark.parametrize(
    "body",
    [
        "return [client.go() for client in others]",
        "return {k: client.go() for k, (client, *_) in others}",
        "try: ...\n    except E as client: client.go()",
        "match others:\n        case [client]: client.go()",
        "match others:\n        case {**client}: client.go()",
        "from other import client\n    client.go()",
        "import client\n    client.go()",
        "def client(): ...\n    client.go()",
        "def make(): return Quick()\n    make().go()",
        "Slow = Quick\n    Slow().go()",
        "Local().where().run()",
        "Local.new().run()",
        "Quick().go()",
        "Quick.go(1)",
        "First()",
        "FirstGo().go()",
        "Property().x",
        "Makes().kind()",
        "k = Called; k()",
        "with Raw(1) as c: c.go()",
        "with opened(): ...",
        "await spawn(1, slow())",
        "await spawn(name=1, coroutine=slow())",
        "x = start()",
    ],
)
def test_what_a_name_does_not_stand_for_is_not(report, body: str):
    app = f"from slow import *\nasync def f(session, others):\n    {body}"
    assert report(app, slow=SLOW).ok


@pytest.mark.parametrize("params", ["*client", "**client", "client"])
def test_a_parameter_hides_a_variable(report, params: str):
    assert report(f"{SLOW}def f(session, {params}): client.go()").ok


def test_an_import_in_a_function_is_only_its_own(report):
    app = """
def a():
    from slow import make
    make().go()
def b(session):
    from quick import make
    make().go()
def c(session):
    from slow import make
    make().go()
"""
    quick = "class Quick:\n    def go(self): ...\ndef make(): return Quick()"
    assert only(report(app, slow=SLOW, quick=quick)).function == "c"


def test_cls_is_a_class_only_as_a_first_parameter(report):
    app = """
import requests
class Pool:
    def __init__(self): requests.get("u")
    {decorator}
    def grow({params}, session):
        {body}
        cls()
"""
    grow = {"decorator": "", "params": "self", "body": "cls = session.kind"}
    assert report(app.format(**grow)).ok
    assert report(app.format(**grow | {"params": "self, cls", "body": ""})).ok
    assert not report(app.format(decorator="@classmethod", params="cls", body="")).ok


def test_super_is_typed_and_only_runs_when_called(report):
    app = f"""{SLOW}
class D(Makes):
    def f(self, session): super().make().go()
"""
    assert only(report(app)).call == "super().make().go"
    mine = "from redis import Redis\nclass Mine(Redis):\n    def f(self, session): return super().{}"
    rule = dataclasses.replace(RULE, forbids=("redis.Redis",))
    assert report(mine.format("timeout"), rule=rule).ok
    assert not report(mine.format("get(1)"), rule=rule).ok


def test_a_with_is_reported_once(report):
    assert (
        only(report(f"{SLOW}def f(session):\n    with Synced(): ...")).call
        == "Synced()"
    )


def test_a_nested_class_does_not_hide_an_imported_one(report):
    app = "from slow import Slow\nclass Config:\n    class Slow:\n        def go(self): ...\n"
    assert not report(app + "def f(session, c: Slow): c.go()", slow=SLOW).ok


def test_giving_an_object_a_function_does_not_run_it(report):
    app = "import requests\ndef slow(): requests.get(1)\ndef f(session):\n"
    app += "    box = Box(slow)\n    box.function = slow"
    assert report(app).ok


def test_generated_code_is_checked(report):
    either = " or ".join(["a"] * 200_000)
    assert report(f"def f(session, a):\n    x = {either}\n    x.go()").ok
    chain = "B()" + ".go()" * 3_000
    assert report(
        f"class B:\n    def go(self): return self\ndef f(session): {chain}"
    ).ok


def test_a_module_that_nests_functions_has_variables(report):
    app = f"{SLOW}found = make()\ndef outer():\n    def inner(): ...\ndef f(session): found.go()"
    assert only(report(app)).call == "found.go"


@pytest.mark.parametrize(
    ("opened_by", "opened", "is_ok"),
    [
        ("*_session", "http_session()", True),
        ("http_session", "http_session()", False),
        ("*_session", "db_session()", False),
        ("*_session", "http_session(), db_session()", False),
        ("*_session", "db_session(), http_session()", False),
    ],
)
def test_a_client_a_glob_matches_is_not_held(
    report, opened_by: str, opened: str, is_ok: bool
):
    app = f"""
import requests
def http_session(): return requests.Session()
def f():
    with {opened} as s: requests.get("u")
"""
    rule = dataclasses.replace(opens((opened_by,)), forbids=unheld.HTTP)
    assert (not report(app, rule=rule).violations) is is_ok


def test_what_an_unknown_function_gives_does_not_spread(report):
    app = f"""{SLOW}
def get(url):
    found = registry(url)
    return found(url)
class Holder:
    client: Slow
class Client:
    @property
    def client(self): return get(1)
    def f(self, session): self.client.go()
"""
    assert only(report(app)).call == "self.client.go"


MORE = f"""{SLOW}
import typing
class Base:
    def save(self): ...
class Audit(Base):
    def save(self): super().save()
class Saves(Base):
    def save(self): requests.post("u")
class Doc(Audit, Saves): ...
class K1(Quick, Slow): ...
class K2(Slow): ...
class QuickFirst(K1, K2): ...
class K3(Slow, Quick): ...
class K4(Quick): ...
class SlowFirst(K3, K4): ...
class Reopens(Slow):
    def __enter__(self): return super().__enter__()
class AnyEnter(Slow):
    def __enter__(self) -> typing.Any: return self
class Parent:
    kind = Asks
    client = Slow()
class Child(Parent):
    kind = Quick
    client = Property()
def anything() -> typing.Any: return Slow()
async def later(coroutine):
    task = asyncio.create_task(coroutine)
    task.add_done_callback(print)
    return task
async def direct(coroutine): return asyncio.create_task(coroutine)
async def either(coroutine, background=False):
    if background: asyncio.create_task(coroutine)
    else: await coroutine
async def waits(coroutine):
    task = asyncio.create_task(coroutine)
    await asyncio.wait({{task}})
async def mixed(*coroutines, after):
    await asyncio.gather(*coroutines)
    asyncio.create_task(after)
async def shifted(client=client, coroutine=None, after=None):
    asyncio.create_task(after)
    await coroutine
class Spawns:
    async def run(self, coroutine): asyncio.create_task(coroutine)
class Waits(Spawns):
    async def run(self, coroutine): await coroutine
def starts(): return [asyncio.create_task(slow()) for _ in range(3)]
def starts_one(x): return asyncio.create_task(slow()) if x else None
kept = set()
"""


@pytest.mark.parametrize(
    "body",
    [
        "Doc().save()",
        "SlowFirst().go()",
        "with Reopens() as c: c.go()",
        "with AnyEnter() as c: c.go()",
        "anything().go()",
        "from more import Quick as Q\n    x: Q = others; x.go()",
        "return [client for client in client.go()]",
        "await later(slow())",
        "await direct(slow())",
        "t = later(slow()); await t",
        "await either(slow())",
        "await waits(slow())",
        "await mixed(slow(), after=None)",
        "await shifted(None, slow())",
        "r: Spawns = others; await r.run(slow())",
        (
            "try:\n        from fast import helper\n    except ImportError:\n"
            "        def helper(): client.go()\n    helper()"
        ),
        "try: import requests\n    except ImportError: requests = None\n    requests.get(1)",
    ],
)
def test_what_may_run_is_followed(report, body: str):
    app = f"from more import *\nasync def f(session, others):\n    {body}"
    assert "f" in {found.function for found in report(app, more=MORE).violations}


@pytest.mark.parametrize(
    "body",
    [
        "QuickFirst().go()",
        "Child().kind()",
        "Child().client.go()",
        "x = later(slow())",
        "await mixed(after=slow())",
        "await shifted(after=slow())",
        "s = Spawns(); await s.run(slow())",
        "x = starts()",
        "x = starts_one(1)",
    ],
)
def test_what_cannot_run_is_not(report, body: str):
    app = f"from more import *\nasync def f(session, others):\n    {body}"
    assert report(app, more=MORE).ok


def test_a_task_that_is_only_kept_is_not_waited_for(report):
    app = f"""{MORE}
def f(session):
    task = asyncio.create_task(slow())
    kept.add(task)
    task.add_done_callback(kept.discard)
"""
    assert report(app).ok


def test_an_optional_parameter_may_be_of_a_class_below(report):
    app = f"""{SLOW}
def f(session, client=None):
    if client is None:
        client = Quick()
    client.go()
"""
    assert only(report(app)).via[0] == "Louder.go"


def test_a_nested_function_has_its_own_variables(report):
    app = f"""{SLOW}
def outer():
    client = Slow()
    def f(session):
        {{}}client = Quick(1)
        client.go()
"""
    assert report(app.format("")).ok
    assert not report(app.format("nonlocal client; ")).ok


def test_an_import_in_a_function_says_nothing_elsewhere(report):
    app = "def a():\n    from slow import make as open\n    open().go()\n"
    app += "def f(session): open().go()"
    assert report(app, slow=SLOW).ok


def test_the_last_star_import_wins(report):
    quick = "def go(): ..."
    slow = "import requests\ndef go(): requests.get(1)"
    app = "from {} import *\nfrom {} import *\ndef f(session): go()"
    assert report(app.format("a", "b"), a=slow, b=quick).ok
    assert not report(app.format("b", "a"), a=slow, b=quick).ok


@pytest.mark.parametrize("call", ["Asks()", "client.go()"])
def test_an_import_with_a_fallback_is_followed(report, call: str):
    app = (
        "try: from slow import Asks, client\nexcept ImportError: Asks = client = None\n"
    )
    assert not report(app + f"def f(session): {call}", slow=SLOW).ok


def test_a_lock_that_has_a_forbidden_method_is_held(report):
    app = "from db import Session\ndef write_session() -> Session: ...\n"
    app += "def f():\n    with write_session() as s: s.refresh(1)"
    held = unheld.Held("tx", opened_by=("*_session",))
    assert not report(app, rule=unheld.Rule("r", held, ("Session.refresh",))).ok


def test_cls_may_be_a_class_below(report):
    app = """
import requests
class Base:
    @classmethod
    def create(cls, session): return cls()
class Sub(Base):
    def __init__(self): requests.get("u")
"""
    assert only(report(app)).via[0] == "Sub.__init__"


INHERITED = """
import requests

class Base:
    def delete(self): return self._delete(lambda one: self.remove(one))
    def _delete(self, remove): return remove(self)
    def remove(self, one): ...
class Room(Base):
    def remove(self, one): requests.get("u")
class Note(Base):
    def remove(self, one): ...
class Big(Room): ...
class Sticky(Note): ...

def f(session, one: {cls}): one.delete()
"""


@pytest.mark.parametrize(
    ("cls", "is_found"),
    [
        ("Base", True),
        ("Room", True),
        ("Big", True),
        ("Note", False),
        ("Sticky", False),
    ],
)
def test_an_inherited_method_runs_as_the_class_it_is_called_on(report, cls, is_found):
    found = report(INHERITED.format(cls=cls))
    assert any(one.function == "f" for one in found.violations) is is_found


@pytest.mark.parametrize(("cls", "is_found"), [("Loud", True), ("Quiet", False)])
def test_super_runs_as_the_class_it_is_called_on(report, cls, is_found):
    app = f"""
import requests

class Base:
    def save(self): self.after()
    def after(self): ...
class Quiet(Base):
    def save(self): super().save()
class Loud(Base):
    def save(self): super().save()
    def after(self): requests.get("u")

def f(session, one: {cls}): one.save()
"""
    assert report(app).ok is not is_found


def test_a_class_that_is_built_runs_its_own_hooks(report):
    app = """
import requests

class Base:
    def __init__(self): self.setup()
    def setup(self): ...
class Slow(Base):
    def setup(self): requests.get("u")
class Fast(Base): ...

def f(session): Fast()
def g(session): Slow()
def h(session): Base()
"""
    assert [one.function for one in report(app).violations] == ["g"]


TYPED = """
import asyncio
import requests
from collections.abc import Awaitable, Callable, Iterator, Mapping
from contextlib import AbstractContextManager
from dataclasses import dataclass
from typing import Any, Generic, Self, TypeAlias, TypeVar, cast

T = TypeVar("T")
T_co = TypeVar("T_co", covariant=True)

class Slow:
    def go(self): requests.get("u")
class Fast:
    def go(self): ...

class Result(Generic[T_co]):
    def unwrap(self) -> T_co: ...
@dataclass
class Ok(Result[T_co]):
    value: T_co
class Err(Result[Any]): ...

class Repo(Generic[T]):
    model: type[T]
    one: T
    def get(self) -> T: ...
    def every(self) -> list[T]: ...
    def me(self) -> Self: ...
    def __iter__(self) -> Iterator[T]: ...
    def __getitem__(self, key) -> T: ...
class SlowRepo(Repo[Slow]): ...
class FastRepo(Repo[Fast]): ...
class New[V]:
    def get(self) -> V: ...
class Bound[V: Slow]:
    def get(self) -> V: ...
class Later[V]:
    def __await__(self) -> Generator[Any, Any, V]: ...
class Registry(dict[str, Slow]): ...

Found = Ok[Slow] | Err
type Either = Ok[Slow] | Err
Alias: TypeAlias = "list[Slow]"

"""


@pytest.mark.parametrize(
    ("params", "body"),
    [
        ("xs: list[Slow]", "for x in xs: x.go()"),
        ("xs: list[Slow]", "xs[0].go()"),
        ("xs: list[Slow]", "xs[1:][0].go()"),
        ("xs: list[Slow]", "xs.pop().go()"),
        ("xs: list[Slow]", "next(iter(xs)).go()"),
        ("xs: list[Slow]", "[x.go() for x in xs]"),
        ("xs: list[Slow]", "ys = [x for x in xs if x]; ys[0].go()"),
        ("xs: list[Slow]", "[y.go() for y in sorted(xs, key=str)]"),
        ("xs: list[Slow]", "for i, x in enumerate(xs): x.go()"),
        ("xs: list[Slow], ys: list[Fast]", "for x, y in zip(xs, ys): x.go()"),
        ("xs: list[list[Slow]]", "for ys in xs:\n        for y in ys: y.go()"),
        ("xs: 'list[Slow] | None'", "for x in xs: x.go()"),
        ("xs: tuple[Slow, ...]", "xs[3].go()"),
        ("xs: tuple[Fast, Slow]", "xs[1].go()"),
        ("xs: tuple[Fast, Slow]", "a, b = xs; b.go()"),
        ("xs: dict[str, Slow]", "xs['a'].go()"),
        ("xs: dict[str, Slow]", "xs.get('a').go()"),
        ("xs: Mapping[str, Slow]", "for x in xs.values(): x.go()"),
        ("xs: dict[str, Slow]", "for k, x in xs.items(): x.go()"),
        ("xs: dict[Slow, str]", "for x in xs: x.go()"),
        ("xs: Registry", "xs['a'].go()"),
        ("xs: Alias", "xs[0].go()"),
        ("x: type[Slow]", "x().go()"),
        ("x: Callable[[], Slow]", "x().go()"),
        ("x: AbstractContextManager[Slow]", "with x as y: y.go()"),
        ("x", "cast(Slow, x).go()"),
        ("x", "cast('list[Slow]', x)[0].go()"),
        ("x", "xs = [Slow()]; xs[0].go()"),
        ("x", "xs = {'a': Slow()}; xs['a'].go()"),
        ("x", "a, b = Fast(), Slow(); b.go()"),
        ("x: Repo[Slow]", "x.get().go()"),
        ("x: Repo[Slow]", "x.one.go()"),
        ("x: Repo[Slow]", "x.model().go()"),
        ("x: Repo[Slow]", "x.every()[0].go()"),
        ("x: Repo[Slow]", "x.me().get().go()"),
        ("x: Repo[Slow]", "x[0].go()"),
        ("x: Repo[Slow]", "for y in x: y.go()"),
        ("x: SlowRepo", "x.get().go()"),
        ("x: New[Slow]", "x.get().go()"),
        ("x: Bound", "x.get().go()"),
        ("x: Ok[Slow] | Err", "x.unwrap().go()"),
        ("x: Found", "x.unwrap().go()"),
        ("x: Either", "x.unwrap().go()"),
        ("x: Found", "match x:\n        case Ok(y): y.go()"),
        ("x: Found", "match x:\n        case Ok(value=y): y.go()"),
        ("x: Result[Slow]", "match x:\n        case Ok(y): y.go()"),
        ("x: Found", "match x:\n        case Ok(Slow() as y): y.go()"),
        ("x: Ok[tuple[Fast, Slow]]", "match x:\n        case Ok((_, y)): y.go()"),
        ("x", "match x:\n        case Slow() as y: y.go()"),
        ("x: dict[str, Slow]", "match x:\n        case {'a': y}: y.go()"),
    ],
)
def test_what_a_generic_is_given_is_followed(report, params, body):
    app = f"{TYPED}\ndef f(session, {params}):\n    {body}\n"
    assert [one.function for one in report(app).violations] == ["f"]
    fast = app.replace("requests.get", "print")
    assert report(fast).ok


@pytest.mark.parametrize(
    ("params", "body"),
    [
        ("xs: list[Slow], ys: list[Fast]", "for y in ys: y.go()"),
        ("xs: list[Slow]", "xs.go()"),
        ("xs: tuple[Fast, Slow]", "xs[0].go()"),
        ("xs: tuple[Fast, Slow]", "a, b = xs; a.go()"),
        ("xs: dict[Slow, Fast]", "xs['a'].go()"),
        ("xs: dict[str, Slow]", "for x in xs: x.go()"),
        ("x: Repo[Fast]", "x.get().go()"),
        ("x: FastRepo", "x.get().go()"),
        ("x: FastRepo", "x.one.go()"),
        ("x: Ok[Fast] | Err", "match x:\n        case Ok(y): y.go()"),
        ("x: Found", "match x:\n        case Err() as y: y.go()"),
        ("x: 'Literal[\"Slow\"]'", "x.go()"),
        ("xs: list[Slow]", "[x for x in xs]; [x.go() for x in [Fast()]]"),
    ],
)
def test_a_generic_gives_only_what_it_is_given(report, params, body):
    app = f"{TYPED}\ndef f(session, {params}):\n    {body}\n"
    assert report(app).ok


@pytest.mark.parametrize(
    "awaited", ["Awaitable[Slow]", "asyncio.Task[Slow]", "Later[Slow]"]
)
def test_waiting_for_a_value_gives_what_it_is_given(report, awaited):
    app = f"{TYPED}\nasync def f(session, x: {awaited}): (await x).go()\n"
    assert [one.function for one in report(app).violations] == ["f"]


def test_a_method_reads_what_its_class_is_given(report):
    app = f"""{TYPED}
class Base(Generic[T]):
    def run(self): self.make().go()
    def make(self) -> T: ...
class SlowOne(Base[Slow]): ...
class FastOne(Base[Fast]): ...

def f(session, x: SlowOne): x.run()
def g(session, x: FastOne): x.run()
"""
    assert "g" not in [one.function for one in report(app).violations]


def test_a_generic_out_of_the_files_gives_a_pattern_its_only_type(report):
    app = f"""{TYPED}
from results import Good, Two

def f(session, x: Good[Slow]):
    match x:
        case Good(y): y.go()
def g(session, x: Two[Slow, Fast]):
    match x:
        case Two(y): y.go()
"""
    assert [one.function for one in report(app).violations] == ["f"]


def test_types_that_nest_without_end_are_cut(report):
    app = """
class Box[T]:
    def deeper(self) -> "Box[Box[T]]": ...
    def pair(self) -> "Box[tuple[T, T]]": ...

class Holder:
    def __init__(self):
        self.box = Box().deeper().pair()
        self.box = self.box.deeper().pair()
        self.items = [self.items, self.box]

def f(session, x: Box[Box[int]]): x.deeper().deeper().pair().pair().deeper()
"""
    assert report(app).ok
