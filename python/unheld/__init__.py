"""Finds slow calls made while something meant to be held briefly is held."""

import dataclasses
import os
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Final

from unheld import _unheld

__all__ = [
    "HTTP",
    "Held",
    "Report",
    "Rule",
    "SkippedFile",
    "StaleException",
    "UnknownName",
    "Violation",
    "check",
]

HTTP: Final = (
    "*AsyncClient",
    "*ClientSession",
    *(
        f"{module}.{function}"
        for module in ("aiohttp", "httpx", "httpx2", "requests")
        for function in (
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
    ),
)
"""Requests made with aiohttp, httpx, httpx2 or requests, to unpack into `Rule.forbids`."""


@dataclasses.dataclass(frozen=True)
class Held:
    """Something a block or a function holds until it ends."""

    name: str
    opened_by: tuple[str, ...] = ()
    """Names of what a `with` or `async with` opens to hold it: `*_session` for
    `db.write_session()`, `*lock` for `self.lock`."""
    passed_as: tuple[str, ...] = ()
    """How a function is handed it: the name of an unannotated parameter (`session`), or an
    annotation as the source writes it (`AsyncSession`)."""


@dataclasses.dataclass(frozen=True)
class Rule:
    """Calls that must not be made while something is held."""

    id: str
    held: Held
    forbids: tuple[str, ...]
    """Classes (`Mailer`, `*Client`), methods (`Cache.refresh`) and functions
    (`asyncio.sleep`, `app.images.resize`).

    What a class forbids follows from the code. An abstract class forbids its abstract async
    methods, another class in the code its async methods and its subclasses', and a class
    from elsewhere, or a name with a `*`, every call through it."""
    fix: str = ""
    exceptions: Mapping[str, str] = dataclasses.field(default_factory=dict[str, str])
    """Functions, as `package.module.qualname`, that may break the rule, each with why.
    Their callers may too."""


@dataclasses.dataclass(frozen=True)
class Violation:
    """A forbidden call made while something is held."""

    rule: Rule
    path: Path
    line: int
    function: str
    """The function that makes it, as `Class.method`."""
    call: str
    """The call as written, such as `self._sync`."""
    held_from: int
    """The line where the thing was opened, or of the function that was handed it."""
    via: tuple[str, ...]
    """The functions the call goes through to reach a forbidden one, which comes last. Empty
    when the call is itself forbidden."""

    def __str__(self) -> str:
        path = f" -> {' -> '.join(self.via)}" if self.via else ""
        return (
            f"{self.path}:{self.line}: {self.function} calls {self.call}{path} "
            f"in the {self.rule.held.name} held from line {self.held_from}"
        )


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
class UnknownName:
    """A function or method a rule names that its package or class does not define."""

    rule: Rule
    name: str

    def __str__(self) -> str:
        return f"{self.rule.id} names {self.name}, which is not defined"


@dataclasses.dataclass(frozen=True)
class SkippedFile:
    """A file left out because it does not parse."""

    path: Path
    reason: str


@dataclasses.dataclass(frozen=True)
class Report:
    findings: tuple[Violation | StaleException | UnknownName, ...]
    skipped: tuple[SkippedFile, ...]

    @property
    def ok(self) -> bool:
        """Whether every file was read and no rule is broken."""
        return not self.findings and not self.skipped


def check(
    paths: Iterable[str | os.PathLike[str]],
    *,
    root: str | os.PathLike[str],
    rules: Iterable[Rule],
) -> Report:
    """Check Python files, imported from the directory `root`, against every rule at once.

    Raises:
        ValueError: a rule names something that cannot be matched, or a path is not in `root`.
        OSError: a file cannot be read.
    """
    rules = tuple(rules)
    violations, stale, unknown, skipped = _unheld.check(
        root,
        list(paths),
        [
            (
                rule.held.opened_by,
                rule.held.passed_as,
                rule.forbids,
                tuple(rule.exceptions),
            )
            for rule in rules
        ],
    )
    return Report(
        findings=(
            *(
                Violation(
                    rules[rule], path, line, function, call, held_from, tuple(via)
                )
                for rule, path, line, function, call, held_from, via in violations
            ),
            *(
                StaleException(rules[rule], function, is_defined)
                for rule, function, is_defined in stale
            ),
            *(UnknownName(rules[rule], name) for rule, name in unknown),
        ),
        skipped=tuple(SkippedFile(path, reason) for path, reason in skipped),
    )
