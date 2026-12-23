import dataclasses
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
            "app/main.py": app,
            **{f"{name}.py": source for name, source in others.items()},
        }
        for name, source in files.items():
            (tmp_path / name).parent.mkdir(exist_ok=True)
            (tmp_path / name).write_text(source)
        return unheld.check(
            [tmp_path / name for name in files], root=tmp_path, rules=[rule]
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
        function="Service.f",
        call="notify",
        held_from=6,
        via=("notify", "Mailer.send"),
    )
    assert str(found).endswith(
        "main.py:8: Service.f calls notify -> notify -> Mailer.send in the session held from line 6"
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
    "name", ["", "*", "a*b", "httpx", "pkg.Client", "pkg.Client.send"]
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
    [found] = unheld.check(paths, root=tmp_path, rules=[RULE, lock]).findings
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
    with lock.reader, open("a"), lock[0]:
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
