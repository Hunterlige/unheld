"""Finds slow calls made while something meant to be held briefly is held."""

import collections
import dataclasses
import importlib.metadata
import os
import site
import sys
from collections.abc import Iterable, Iterator, Mapping
from pathlib import Path
from typing import Final

from unheld import _unheld

__all__ = [
    "HTTP",
    "Coverage",
    "Held",
    "NothingHeld",
    "Problem",
    "Report",
    "Rule",
    "SkippedFile",
    "StaleAcceptance",
    "StaleException",
    "Step",
    "UnknownName",
    "Violation",
    "WrongRoot",
    "check",
]

__version__: Final = importlib.metadata.version("unheld")

_REQUESTS = (
    "delete",
    "get",
    "head",
    "options",
    "patch",
    "post",
    "put",
    "request",
    "stream",
)

HTTP: Final = (
    *(
        f"{client}.{method}"
        for client in (
            "*AsyncClient",
            "*ClientSession",
            "httpx.Client",
            "httpx2.Client",
            "requests.Session",
        )
        for method in (*_REQUESTS, "send", "ws_connect")
    ),
    *(
        f"{module}.{function}"
        for module in ("aiohttp", "httpx", "httpx2", "requests")
        for function in _REQUESTS
    ),
)
"""Requests made with aiohttp, httpx, httpx2 or requests, to unpack into `Rule.forbids`."""


def _names(field: str, names: Iterable[str]) -> tuple[str, ...]:
    if isinstance(names, str):
        raise TypeError(f"{field}: expected a tuple of names, as ({names!r},)")
    names = tuple(names)
    for name in names:
        if not isinstance(name, str):
            raise TypeError(
                f"{field}: expected names, not {type(name).__name__}; "
                "unpack a tuple of them with `*`"
            )
    return names


@dataclasses.dataclass(frozen=True)
class Held:
    """Something a block or a function holds until it ends.

    A name matches the last parts of what the code writes, or of what it imports:
    `transaction.atomic` matches `django.db.transaction.atomic()`. It can hold one `*`, at its
    start or its end.
    """

    name: str
    opened_by: tuple[str, ...] = ()
    """What a `with`, an `async with` or a decorator opens to hold it: `*_session` for
    `db.write_session()`, `*lock` for `self.lock`, `*_locks` for `self.user_locks[id]`."""
    passed_as: tuple[str, ...] = ()
    """How a function is handed it: the name of an unannotated parameter (`session`), or an
    annotation (`AsyncSession`)."""
    released_by: tuple[str, ...] = ()
    """Methods of it that let it go early, such as `commit`. A call to one ends the hold for the
    statements after it in the same block."""

    def __post_init__(self) -> None:
        for field in ("opened_by", "passed_as", "released_by"):
            object.__setattr__(self, field, _names(field, getattr(self, field)))


@dataclasses.dataclass(frozen=True)
class Rule:
    """Calls that must not be made while something is held."""

    id: str
    held: Held
    forbids: tuple[str, ...]
    """Classes (`Mailer`, `*Client`, `redis.Redis`), every method of one (`Storage.*`), methods
    (`Cache.refresh`, `redis.Redis.get`) and functions (`asyncio.sleep`, `app.images.resize`).

    What a class forbids follows from the code. An abstract class forbids its abstract async
    methods, another class in the code its async methods and its subclasses', and a class
    from elsewhere, or a name with a `*`, every call through it. A class from elsewhere named
    with its module, as `subprocess.Popen`, may not be created either."""
    fix: str = ""
    """What to do instead, shown with each violation."""
    exceptions: Mapping[str, str] = dataclasses.field(
        default_factory=dict[str, str], hash=False
    )
    """Functions, as `package.module.qualname`, that may break the rule, each with why.
    Their callers may too."""

    def __post_init__(self) -> None:
        object.__setattr__(self, "forbids", _names("forbids", self.forbids))


@dataclasses.dataclass(frozen=True)
class Step:
    """A function on the way to a forbidden call, or the call itself."""

    name: str
    path: Path
    line: int
    """Where the function is defined, or where a call out of the checked files is made."""

    def __str__(self) -> str:
        return f"{_short(self.name)} ({self.path}:{self.line})"


@dataclasses.dataclass(frozen=True)
class Violation:
    """A forbidden call made while something is held."""

    rule: Rule
    path: Path
    line: int
    module: str
    function: str
    """The function that makes it, as `Class.method`."""
    call: str
    """The call as written, such as `self._sync`."""
    held_from: int
    """The line where the thing was opened, or of the parameter it was handed as."""
    steps: tuple[Step, ...]
    """What the call goes through to reach a forbidden one, which comes last. Empty when the
    call is itself forbidden."""

    @property
    def qualname(self) -> str:
        """The function that makes the call, as `Rule.exceptions` names it."""
        return f"{self.module}.{self.function}" if self.module else self.function

    @property
    def via(self) -> tuple[str, ...]:
        """The names of `steps`."""
        return tuple(step.name for step in self.steps)

    @property
    def key(self) -> str:
        """What stays the same when lines move, for `Report.accept`."""
        return f"{self.rule.id}: {self.qualname} calls {self.call}"

    def __str__(self) -> str:
        return f"{self.path}:{self.line}: {self.rule.id}: {self._described()}"

    def _described(self) -> str:
        via = [_short(name) for name in self.via]
        # `notify -> notify` says nothing more than `notify`.
        if len(via) > 1 and via[0].split(".")[-1] == self.call.split(".")[-1]:
            via = via[1:]
        return (
            f"{self.function} calls {' -> '.join([_short(self.call), *via])} "
            f"in the {self.rule.held.name} held from line {self.held_from}"
        )


_SHOWN: Final = 8
"""How many missing packages to name."""


def _count(number: int, noun: str) -> str:
    return f"{number} {noun}" if number == 1 else f"{number} {noun}s"


def _short(call: str) -> str:
    return call if len(call) <= 60 else f"{call[:57]}..."


@dataclasses.dataclass(frozen=True)
class StaleException:
    """An exception with nothing left to except."""

    rule: Rule
    function: str
    is_defined: bool
    """Whether the function exists, and so no longer breaks the rule."""

    def __str__(self) -> str:
        reason = "no longer breaks the rule" if self.is_defined else "is not defined"
        return f"{self.rule.id} excepts {self.function}, which {reason}"


@dataclasses.dataclass(frozen=True)
class StaleAcceptance:
    """A violation that was accepted and is gone."""

    key: str

    def __str__(self) -> str:
        return f"accepted, but no longer found: {self.key}"


@dataclasses.dataclass(frozen=True)
class UnknownName:
    """A name a rule forbids that stands for nothing in the package or class it is in."""

    rule: Rule
    name: str
    is_defined: bool = False
    """Whether it is a class, but one with no async method to forbid."""

    def __str__(self) -> str:
        if self.is_defined:
            return (
                f"{self.rule.id} names {self.name}, which has no async method: "
                f"name its methods, or all of them as {self.name}.*"
            )
        return f"{self.rule.id} names {self.name}, which is not defined"


@dataclasses.dataclass(frozen=True)
class NothingHeld:
    """A rule whose held thing is never held, and so that checks nothing."""

    rule: Rule

    def __str__(self) -> str:
        held = self.rule.held
        names = ", ".join((*held.opened_by, *held.passed_as))
        return f"{self.rule.id} checks nothing: the code never holds {names}"


@dataclasses.dataclass(frozen=True)
class WrongRoot:
    """A root that most imports between the files do not resolve from."""

    suggested: Path
    imports: int
    """How many imports would resolve from it."""

    def __str__(self) -> str:
        return (
            f"wrong root: {self.imports} imports would resolve from {self.suggested}, "
            "more than from the root given"
        )


Problem = StaleException | StaleAcceptance | UnknownName | NothingHeld | WrongRoot
"""Something wrong with the check itself, rather than with the code."""


@dataclasses.dataclass(frozen=True)
class SkippedFile:
    """A file left out because it does not parse."""

    path: Path
    line: int | None
    reason: str

    def __str__(self) -> str:
        line = "" if self.line is None else f":{self.line}"
        return f"{self.path}{line}: skipped: {self.reason}"


@dataclasses.dataclass(frozen=True)
class Coverage:
    """What one rule looked at."""

    rule: Rule
    held: int
    """Blocks and functions that hold the thing."""
    calls: int
    """Calls made while it is held."""
    unresolved: int
    """Those of them made on a value whose type could not be told, and so not followed."""
    unmatched: tuple[str, ...]
    """Names of the rule that nothing in the code matches."""

    def __str__(self) -> str:
        text = (
            f"{self.rule.id}: held in {_count(self.held, 'place')}, "
            f"with {_count(self.calls, 'call')}, "
            f"{self.unresolved} of them not followed"
        )
        # Nobody uses every client that HTTP names.
        unmatched = [name for name in self.unmatched if name not in HTTP]
        return f"{text}; nothing matches {', '.join(unmatched)}" if unmatched else text


@dataclasses.dataclass(frozen=True)
class Report:
    violations: tuple[Violation, ...]
    problems: tuple[Problem, ...]
    skipped: tuple[SkippedFile, ...]
    coverage: tuple[Coverage, ...]
    """What each rule looked at, in the order of the rules."""
    missing: tuple[str, ...] = ()
    """Packages the files import that were not found, and so what is made with them is not
    known."""

    @property
    def findings(self) -> tuple[Violation | Problem, ...]:
        """The violations, then the problems."""
        return (*self.violations, *self.problems)

    @property
    def ok(self) -> bool:
        """Whether every file was read, every rule checked something and none is broken."""
        return not self.findings and not self.skipped

    def accept(self, keys: Iterable[str]) -> "Report":
        """Leaves out the violations with these keys, each as many times as it is given.

        A key with no violation left is a problem, so that a list of them can only shrink.
        """
        accepted = collections.Counter(keys)
        violations = []
        for violation in self.violations:
            if accepted[violation.key] > 0:
                accepted[violation.key] -= 1
            else:
                violations.append(violation)
        stale = map(StaleAcceptance, sorted(accepted.elements()))
        return dataclasses.replace(
            self, violations=tuple(violations), problems=(*self.problems, *stale)
        )

    def __str__(self) -> str:
        """Every finding, with the violations that end in one call together."""
        return "\n".join(self._lines())

    def _lines(self) -> Iterator[str]:
        ends = collections.defaultdict[
            tuple[Rule | str, Step | None, int], list[Violation]
        ](list)
        for index, violation in enumerate(self.violations):
            end = violation.steps[-1] if violation.steps else None
            ends[violation.rule.id, end, 0 if end else index].append(violation)
        for (_, end, _), together in ends.items():
            rule = together[0].rule
            if end is not None and len(together) > 1:
                yield f"{rule.id}: {len(together)} calls end in {end}"
                for violation in together:
                    yield f"    {violation.path}:{violation.line}: {violation._described()}"
            else:
                yield str(together[0])
                yield from (f"    -> {step}" for step in together[0].steps)
            if rule.fix:
                yield f"    fix: {rule.fix}"
        yield from map(str, self.problems)
        yield from map(str, self.skipped)
        yield from map(str, self.coverage)
        if self.missing:
            some = ", ".join(self.missing[:_SHOWN])
            more = len(self.missing) - _SHOWN
            others = f" and {more} more" if more > 0 else ""
            yield f"packages not found, and so not followed: {some}{others}"
        yield (
            f"{_count(len(self.violations), 'violation')}, "
            f"{_count(len(self.problems), 'problem')}, "
            f"{_count(len(self.skipped), 'file')} skipped"
        )


def check(
    paths: Iterable[str | os.PathLike[str]],
    *,
    root: str | os.PathLike[str] | Iterable[str | os.PathLike[str]],
    rules: Iterable[Rule],
    packages: Iterable[str | os.PathLike[str]] | None = None,
) -> Report:
    """Check Python files against every rule at once.

    `paths` are files, or directories to find `.py` files in. `root` is the directory they are
    imported from, or several.

    What the files import from elsewhere is read for its types, and not checked. `packages` are
    the virtual environments, or the directories such as `site-packages`, to find it in: those of
    the Python that runs this if not given, and none if empty.

    Raises:
        ValueError: a rule cannot mean anything, there is nothing to check, or a path is not in
            `root`.
        OSError: a file cannot be read.
    """
    if isinstance(paths, str):
        raise TypeError(f"paths: expected a list of paths, as [{paths!r}]")
    rules = tuple(rules)
    repeated = [
        id for id, n in collections.Counter(rule.id for rule in rules).items() if n > 1
    ]
    if repeated:
        raise ValueError(f"two rules have the id {repeated[0]!r}")
    if isinstance(packages, str):
        raise TypeError(f"packages: expected a list of paths, as [{packages!r}]")
    roots = [root] if isinstance(root, str | os.PathLike) else list(root)
    violations, stale, unknown, wrong_root, skipped, coverage, missing = _unheld.check(
        roots,
        list(_files(paths)),
        list(_directories(packages)),
        [
            (
                rule.id,
                rule.held.opened_by,
                rule.held.passed_as,
                rule.held.released_by,
                rule.forbids,
                tuple(rule.exceptions),
            )
            for rule in rules
        ],
    )
    covered = tuple(
        Coverage(rule, held, calls, unresolved, tuple(unmatched))
        for rule, (held, calls, unresolved, unmatched) in zip(
            rules, coverage, strict=True
        )
    )
    return Report(
        violations=tuple(
            Violation(
                rules[rule],
                path,
                line,
                module,
                function,
                call,
                held_from,
                tuple(Step(*step) for step in steps),
            )
            for rule, path, line, module, function, call, held_from, steps in violations
        ),
        problems=(
            *([WrongRoot(*wrong_root)] if wrong_root else ()),
            *(NothingHeld(one.rule) for one in covered if not one.held),
            *(
                UnknownName(rules[rule], name, not is_missing)
                for rule, name, is_missing in unknown
                if name not in HTTP
            ),
            *(
                StaleException(rules[rule], function, is_defined)
                for rule, function, is_defined in stale
            ),
        ),
        skipped=tuple(SkippedFile(*skip) for skip in skipped),
        coverage=covered,
        missing=tuple(name for name in missing if name not in _PYTHON),
    )


_PYTHON: Final = sys.stdlib_module_names | {"_typeshed"}


def _directories(packages: Iterable[str | os.PathLike[str]] | None) -> list[Path]:
    """The directories that packages are imported from, in order."""
    if packages is None:
        found = [Path(path) for path in site.getsitepackages()]
        if site.ENABLE_USER_SITE:
            found.append(Path(site.getusersitepackages()))
    else:
        found = []
        for package in map(Path, packages):
            if not package.is_dir():
                raise NotADirectoryError(f"packages: no directory {package}")
            if (package / "pyvenv.cfg").is_file():
                found.extend(sorted(package.glob("lib/python*/site-packages")))
                found.extend(package.glob("Lib/site-packages"))
            else:
                found.append(package)
    # A package installed to be edited is where a file says.
    for directory in tuple(found):
        for file in sorted(directory.glob("*.pth")):
            lines = file.read_text(encoding="utf-8", errors="replace").splitlines()
            named = (directory / line.strip() for line in lines if _is_path(line))
            found.extend(path for path in named if path.is_dir())
    return list(dict.fromkeys(found))


def _is_path(line: str) -> bool:
    return bool(line.strip()) and not line.startswith(("#", "import ", "import\t"))


def _files(
    paths: Iterable[str | os.PathLike[str]],
) -> Iterator[str | os.PathLike[str]]:
    for path in paths:
        # Only a name that cannot be a module is worth asking the system about.
        if os.fspath(path).endswith(".py") or not os.path.isdir(path):
            yield path
            continue
        for directory, inner, names in os.walk(path):
            inner[:] = sorted(name for name in inner if not name.startswith("."))
            yield from (
                Path(directory, name) for name in sorted(names) if name.endswith(".py")
            )
