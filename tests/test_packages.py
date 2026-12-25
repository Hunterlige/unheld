"""Installed packages are read for their types, and change nothing else."""

from collections.abc import Callable
from pathlib import Path

import pytest
import unheld

RESULTS = {
    "results/__init__.py": "from ._made import Ok, Result, find, current\nfrom .more import *",
    "results/_made.py": """
from dataclasses import dataclass
from typing import Generic, TypeVar
from clients import Client
T = TypeVar("T")
class Result(Generic[T]):
    def unwrap(self) -> T: ...
    def client(self): return Client()
@dataclass
class Ok(Result[T]):
    given: T
def find() -> Client: ...
current = Client()
""",
    "results/more.py": "class More:\n    def client(self) -> 'Client': ...\n"
    "from clients import Client\n",
    "clients/__init__.py": "from clients._client import Client, get\n",
    "clients/_client.py": """
import httpx
class Base:
    def send(self): ...
class Client(Base):
    def __enter__(self): return self
    def get(self): return httpx.get("u")
    def more(self): return self
    async def aget(self): ...
class Special(Client):
    def get(self): ...
def get(): return Client().get()
""",
    "httpx.py": "class Client:\n    def get(self): ...\ndef get(url): ...\n",
    "typed-stubs/__init__.pyi": "from clients import Client\ndef make() -> Client: ...\n",
    "typed/__init__.py": "def make(): return 1\n",
    "compiled.cpython-314-darwin.so": "",
    "broken/__init__.py": "def (:\nclass Client: ...\n",
}
HEADER = """
import broken, clients, httpx, results
from clients import Client, get
from clients._client import Special
from results import More, Ok, Result, current, find
from typed import make
class Room:
    def slow(self): httpx.get("u")
class Mine(Client):
    def more(self): ...
"""

Check = Callable[..., unheld.Report]


@pytest.fixture
def check(tmp_path: Path) -> Check:
    for name, source in RESULTS.items():
        (tmp_path / "site" / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / "site" / name).write_text(source)

    def check(
        body: str, forbids=("Client",), packages=None, header=HEADER
    ) -> unheld.Report:
        (tmp_path / "src").mkdir(exist_ok=True)
        (tmp_path / "src/app.py").write_text(f"{header}\n{body}\n")
        rule = unheld.Rule("r", unheld.Held("s", passed_as=("session",)), forbids)
        packages = [tmp_path / "site"] if packages is None else packages
        return unheld.check(
            [tmp_path / "src"], root=tmp_path / "src", rules=[rule], packages=packages
        )

    return check


@pytest.mark.parametrize(
    "body",
    [
        "def f(session, x: Result[Room]): x.unwrap().slow()",
        "def f(session, x: Ok[Room]): x.unwrap().slow()",
        "def f(session, x: Ok[Room]): x.given.slow()",
        "def f(session, x: 'results.Ok[Room]'): x.given.slow()",
        "def f(session, x: Result[Room]):\n    match x:\n        case Ok(y): y.slow()",
        "class Rooms(Result[Room]): ...\ndef f(session, x: Rooms): x.unwrap().slow()",
    ],
)
def test_a_type_of_a_package_gives_what_it_says(check: Check, body: str):
    assert [one.function for one in check(body, unheld.HTTP).violations] == ["f"]


@pytest.mark.parametrize(
    "body",
    [
        "def f(session): find().send()",
        "def f(session): results.find().send()",
        "def f(session): current.send()",
        "def f(session): results.current.send()",
        "def f(session): make().send()",
        "def f(session, x: Result): x.client().send()",
        "def f(session, x: More): x.client().send()",
        "def f(session, x: Special): x.get()",
        "def f(session): Mine().get()",
        "client = Client()\ndef f(session):\n    with client.more() as x: x.get()",
    ],
)
def test_a_package_says_which_class_a_value_has(check: Check, body: str):
    assert {one.function for one in check(body).violations} == {"f"}


@pytest.mark.parametrize(
    ("forbids", "body", "is_found"),
    [
        # Every call through a class from elsewhere, and not only its async methods.
        ("Client", "Client().get()", True),
        ("clients.Client", "Client()", True),
        ("clients.Client", "Client().anything()", True),
        ("clients.Client", "clients.Client().get()", True),
        ("clients.Client.get", "Client().get()", True),
        ("clients.Client.get", "Client().send()", False),
        ("clients.Client.get", "clients.Client.get(1)", True),
        ("clients.Client.get", "Special().get()", True),
        ("clients.Client.send", "Client().send()", True),
        ("clients.Client.send", "Mine().send()", True),
        ("*Client", "Client().get()", True),
        ("*Client.get", "Client().get()", True),
        ("clients.get", "get()", True),
        ("clients.get", "clients.get()", True),
        ("clients.get", "retry(get)", False),
        ("clients.get", "find()", False),
        ("clients.missing", "clients.missing()", True),
        ("Mine.send", "Mine().send()", True),
    ],
)
def test_a_rule_means_the_same_with_the_package(check, forbids, body, is_found):
    body = f"def f(session): {body}"
    for packages in (None, ()):
        report = check(body, (forbids,), packages)
        # Only the package says what is above a class of it.
        if packages is None or "Special" not in body:
            assert bool(report.violations) == is_found
        assert not report.problems
        if is_found and packages is None:
            assert not report.coverage[0].unmatched


def test_a_package_is_not_checked(check: Check, tmp_path: Path):
    (tmp_path / "site/results/more.py").write_text(
        "import httpx\nclass More:\n    def go(self, session): httpx.get('u')\n"
    )
    report = check(
        "def f(session, x: More): x.go(session)\ndef g(session): get()", unheld.HTTP
    )
    assert report.ok
    assert report.coverage[0].held == 2


def test_an_attribute_of_a_package_is_not_taken_for_one_of_the_code(check: Check):
    body = "class A:\n    def __init__(self): self.given = Room()\n"
    report = check(f"{body}def f(session, x: Ok): x.given.slow()", unheld.HTTP)
    assert report.ok


def test_it_says_what_it_does_not_find(check: Check):
    header = "import os, app, absent.inner, compiled, broken\nfrom . import x\n"
    body = "def f(session): from other import y; from collections import abc"
    report = check(body, header=header)
    assert report.missing == ("absent", "other")
    assert "packages not found, and so not followed: absent, other" in str(report)
    assert report.ok
    assert check(body, packages=(), header=header).missing == ()

    many = check(body, header="\n".join(f"import p{index:02}" for index in range(30)))
    assert "p05, p06 and 23 more" in str(many)


def test_the_code_wins_over_a_package_of_the_same_name(check: Check, tmp_path: Path):
    (tmp_path / "src").mkdir()
    (tmp_path / "src/results.py").write_text(
        "class Result:\n    def unwrap(self) -> int: ..."
    )
    body = "def f(session, x: Result[Room]): x.unwrap().slow()"
    assert check(body, unheld.HTTP).ok


def test_packages_are_found_in_an_environment(check: Check, tmp_path: Path):
    venv = tmp_path / "venv"
    site = venv / "lib/python3.14/site-packages"
    site.mkdir(parents=True)
    (venv / "pyvenv.cfg").write_text("")
    (site / "edited.pth").write_text(
        f"# a path\nimport os\n\n{tmp_path / 'site'}\ngone\n"
    )
    body = "def f(session): find().send()"
    assert check(body, packages=[venv]).violations
    assert check(body, packages=[str(site)]).violations
    with pytest.raises(NotADirectoryError, match="no directory"):
        check(body, packages=[tmp_path / "gone"])
    with pytest.raises(TypeError, match="expected a list"):
        check(body, packages=str(venv))


def test_the_packages_of_the_python_that_runs_it_are_the_default(tmp_path: Path):
    (tmp_path / "app.py").write_text("import pytest, absent\ndef f(session): ...")
    rule = unheld.Rule("r", unheld.Held("s", passed_as=("session",)), unheld.HTTP)
    report = unheld.check([tmp_path], root=tmp_path, rules=[rule])
    assert report.missing == ("absent",)


def test_packages_that_import_each_other_end(check: Check, tmp_path: Path):
    (tmp_path / "site/one.py").write_text(
        "from two import *\nfrom two import A as B\nclass C(B): ...\ndef make(): return other()\n"
    )
    (tmp_path / "site/two.py").write_text(
        "from one import *\nfrom one import C, make as other\nclass A(C): ...\n"
    )
    header = "from one import A, B, C, D, make\nfrom two import E\n"
    assert check(
        "def f(session, a: A, c: C, d: D): a.x(); c.x(); d.x(); make().x()",
        header=header,
    ).ok
