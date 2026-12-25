import json
from pathlib import Path

import pytest
from unheld._cli import main

CONFIG = """
[tool.unheld]
root = "src"
baseline = "accepted.txt"

[[tool.unheld.rules]]
id = "no-request"
held = { name = "transaction", opened-by = ["transaction.atomic"], released-by = ["commit"] }
forbids = ["unheld.HTTP"]
fix = "Send it after."
exceptions = { "app.excepted" = "why" }
"""
APP = """
import requests

def f():
    with transaction.atomic():
        requests.get("u")

def excepted():
    with transaction.atomic():
        requests.get("u")
"""


@pytest.fixture
def project(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    (tmp_path / "src").mkdir()
    (tmp_path / "src/app.py").write_text(APP)
    (tmp_path / "pyproject.toml").write_text(CONFIG)
    monkeypatch.chdir(tmp_path)
    return tmp_path


def test_it_checks_what_pyproject_says(project: Path, capsys):
    assert main([]) == 1
    out = capsys.readouterr().out
    assert out.startswith("src/app.py:6: no-request: f calls requests.get in the")
    assert "fix: Send it after." in out


def test_a_baseline_accepts_what_there_is(project: Path, capsys):
    assert main(["--write-baseline"]) == 0
    accepted = (project / "accepted.txt").read_text()
    assert accepted == "no-request: app.f calls requests.get\n"
    assert main([]) == 0
    (project / "src/app.py").write_text(APP.replace("def f", "def g"))
    assert main([]) == 1
    out = capsys.readouterr().out
    assert "accepted, but no longer found: no-request: app.f calls requests.get" in out


def test_it_writes_json(project: Path, capsys):
    assert main(["--format", "json"]) == 1
    [found] = json.loads(capsys.readouterr().out)["violations"]
    assert (found["path"], found["line"]) == ("src/app.py", 6)
    assert found["function"] == "app.f"


def test_it_annotates_on_github(project: Path, capsys):
    assert main(["--format", "github"]) == 1
    [line] = capsys.readouterr().out.splitlines()
    assert line.startswith("::error file=src/app.py,line=6,title=no-request::")
    assert line.endswith("%0Afix: Send it after.")


@pytest.mark.parametrize(
    ("old", "new", "message"),
    [
        ("tool.unheld", "tool.other", "no [tool.unheld]"),
        ('root = "src"', "", "missing 'root'"),
        ('root = "src"', 'root = "gone"', "gone"),
        ("opened-by", "opened_by", "unknown key 'opened_by'"),
        ('["unheld.HTTP"]', '"unheld.HTTP"', "'forbids' must be a list"),
        ('["unheld.HTTP"]', '["nope"]', "no-request: forbids"),
        ("[tool.unheld]", "[tool.unheld", "pyproject.toml"),
    ],
)
def test_settings_it_cannot_use_are_an_error(
    project: Path, capsys, old: str, new: str, message: str
):
    (project / "pyproject.toml").write_text(CONFIG.replace(old, new))
    assert main([]) == 2
    assert message in capsys.readouterr().err


def test_it_reads_the_packages_pyproject_says(project: Path, capsys):
    (project / "src/app.py").write_text(f"import absent\n{APP}")
    config = CONFIG.replace("[tool.unheld]", '[tool.unheld]\npackages = ["venv"]')
    (project / "pyproject.toml").write_text(config)
    assert main([]) == 2
    assert "no directory" in capsys.readouterr().err
    (project / "venv").mkdir()
    main(["--format", "json"])
    assert "absent" in json.loads(capsys.readouterr().out)["missing"]
