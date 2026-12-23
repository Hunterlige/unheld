import os
from collections.abc import Sequence
from pathlib import Path

def check(
    root: str | os.PathLike[str],
    paths: Sequence[str | os.PathLike[str]],
    rules: Sequence[tuple[Sequence[str], Sequence[str], Sequence[str], Sequence[str]]],
) -> tuple[
    list[tuple[int, Path, int, str, str, int, list[str]]],
    list[tuple[int, str, bool]],
    list[tuple[int, str]],
    list[tuple[Path, str]],
]: ...
