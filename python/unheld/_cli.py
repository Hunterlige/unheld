"""The `unheld` command, which reads its rules from pyproject.toml."""

import argparse
import dataclasses
import json
import sys
import tomllib
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import Any

import unheld


class ConfigError(Exception):
    """Settings that cannot be used."""


@dataclasses.dataclass(frozen=True)
class Config:
    roots: list[Path]
    paths: list[Path]
    baseline: Path | None
    packages: list[Path] | None
    rules: list[unheld.Rule]


def _take(
    table: Any, where: str, required: Sequence[str], optional: Sequence[str] = ()
) -> dict[str, Any]:
    if not isinstance(table, dict):
        raise ConfigError(f"{where}: expected a table")
    if missing := [key for key in required if key not in table]:
        raise ConfigError(f"{where}: missing {missing[0]!r}")
    if extra := [key for key in table if key not in (*required, *optional)]:
        known = ", ".join((*required, *optional))
        raise ConfigError(f"{where}: unknown key {extra[0]!r}, expected one of {known}")
    return table


def _strings(table: dict[str, Any], key: str, where: str) -> list[str]:
    value = table.get(key, [])
    if not isinstance(value, list) or not all(isinstance(one, str) for one in value):
        raise ConfigError(f"{where}: {key!r} must be a list of strings")
    return value


def _string(table: dict[str, Any], key: str, where: str) -> str:
    value = table.get(key, "")
    if not isinstance(value, str):
        raise ConfigError(f"{where}: {key!r} must be a string")
    return value


def _rule(table: Any, where: str) -> unheld.Rule:
    table = _take(table, where, ("id", "held", "forbids"), ("fix", "exceptions"))
    where = f"rule {table['id']!r}"
    held = _take(
        table["held"],
        f"{where}, held",
        ("name",),
        ("opened-by", "passed-as", "released-by"),
    )
    exceptions = table.get("exceptions", {})
    if not isinstance(exceptions, dict) or not all(
        isinstance(why, str) for why in exceptions.values()
    ):
        raise ConfigError(f"{where}: 'exceptions' must say why for each function")
    forbids: list[str] = []
    for name in _strings(table, "forbids", where):
        forbids.extend(unheld.HTTP if name == "unheld.HTTP" else [name])
    return unheld.Rule(
        id=_string(table, "id", where),
        held=unheld.Held(
            _string(held, "name", where),
            opened_by=tuple(_strings(held, "opened-by", where)),
            passed_as=tuple(_strings(held, "passed-as", where)),
            released_by=tuple(_strings(held, "released-by", where)),
        ),
        forbids=tuple(forbids),
        fix=_string(table, "fix", where),
        exceptions=exceptions,
    )


def load(path: Path) -> Config:
    """Read the settings under `[tool.unheld]`, with paths relative to the file."""
    try:
        settings = tomllib.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise ConfigError(f"{path}: {error.strerror}") from error
    except ValueError as error:
        raise ConfigError(f"{path}: {error}") from error
    table = settings.get("tool", {}).get("unheld")
    if table is None:
        raise ConfigError(f"{path}: no [tool.unheld]")
    where = "tool.unheld"
    table = _take(table, where, ("root", "rules"), ("paths", "packages", "baseline"))
    if isinstance(table["root"], str):
        table = {**table, "root": [table["root"]]}
    if not isinstance(table["rules"], list):
        raise ConfigError(f"{where}: write each rule under [[tool.unheld.rules]]")
    roots = [path.parent / root for root in _strings(table, "root", where)]
    paths = [path.parent / one for one in _strings(table, "paths", where)]
    packages = [path.parent / one for one in _strings(table, "packages", where)]
    baseline = _string(table, "baseline", where)
    return Config(
        roots=roots,
        paths=paths or roots,
        baseline=path.parent / baseline if baseline else None,
        packages=packages if "packages" in table else None,
        rules=[
            _rule(rule, f"{where}.rules[{index}]")
            for index, rule in enumerate(table["rules"])
        ],
    )


def _as_json(report: unheld.Report) -> str:
    return json.dumps(
        {
            "violations": [
                {
                    "rule": one.rule.id,
                    "path": str(one.path),
                    "line": one.line,
                    "function": one.qualname,
                    "call": one.call,
                    "held": one.rule.held.name,
                    "held_from": one.held_from,
                    "steps": [
                        {"name": step.name, "path": str(step.path), "line": step.line}
                        for step in one.steps
                    ],
                    "fix": one.rule.fix,
                    "key": one.key,
                }
                for one in report.violations
            ],
            "problems": [str(problem) for problem in report.problems],
            "skipped": [
                {"path": str(one.path), "line": one.line, "reason": one.reason}
                for one in report.skipped
            ],
            "coverage": [
                {
                    "rule": one.rule.id,
                    "held": one.held,
                    "calls": one.calls,
                    "unresolved": one.unresolved,
                    "unmatched": one.unmatched,
                }
                for one in report.coverage
            ],
            "missing": report.missing,
        },
        indent=2,
    )


def _as_github(report: unheld.Report) -> str:
    """Workflow commands, which GitHub shows as annotations on the lines they name."""

    def escape(text: str) -> str:
        return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")

    def escape_property(text: str) -> str:
        return escape(text).replace(":", "%3A").replace(",", "%2C")

    lines = []
    for one in report.violations:
        message = f"{one}\nfix: {one.rule.fix}" if one.rule.fix else str(one)
        at = f"file={escape_property(str(one.path))},line={one.line}"
        title = escape_property(one.rule.id)
        lines.append(f"::error {at},title={title}::{escape(message)}")
    for skip in report.skipped:
        at = f"file={escape_property(str(skip.path))},line={skip.line or 1}"
        lines.append(f"::error {at}::{escape(str(skip))}")
    lines.extend(f"::error ::{escape(str(problem))}" for problem in report.problems)
    return "\n".join(lines)


def main(arguments: Sequence[str] | None = None) -> int:
    """Check the code: 0 if nothing is found, 1 if something is, 2 if it cannot be checked."""
    parser = argparse.ArgumentParser(prog="unheld", description=unheld.__doc__)
    parser.add_argument(
        "--config",
        type=Path,
        default=Path("pyproject.toml"),
        help="the file with [tool.unheld] (default: pyproject.toml)",
    )
    parser.add_argument(
        "--format", choices=("text", "json", "github"), default="text", dest="style"
    )
    parser.add_argument(
        "--write-baseline",
        action="store_true",
        help="accept every violation there is now, in the file `baseline` names",
    )
    parser.add_argument(
        "--version", action="version", version=f"unheld {unheld.__version__}"
    )
    options = parser.parse_args(arguments)
    try:
        config = load(options.config)
        report = unheld.check(
            config.paths,
            root=config.roots,
            rules=config.rules,
            packages=config.packages,
        )
        if options.write_baseline:
            if config.baseline is None:
                raise ConfigError("name a file as `baseline` in [tool.unheld]")
            keys = sorted(one.key for one in report.violations)
            config.baseline.write_text(
                "".join(f"{key}\n" for key in keys), encoding="utf-8"
            )
            report = report.accept(keys)
        elif config.baseline is not None and config.baseline.exists():
            text = config.baseline.read_text(encoding="utf-8")
            report = report.accept(filter(None, text.splitlines()))
    except (ConfigError, ValueError, OSError) as error:
        print(f"unheld: {error}", file=sys.stderr)
        return 2
    styles: dict[str, Callable[[unheld.Report], str]] = {
        "text": str,
        "json": _as_json,
        "github": _as_github,
    }
    if output := styles[options.style](report):
        print(output)
    return 0 if report.ok else 1
