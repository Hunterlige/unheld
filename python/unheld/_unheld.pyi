import os
from collections.abc import Sequence
from pathlib import Path

def check(
    roots: Sequence[str | os.PathLike[str]],
    paths: Sequence[str | os.PathLike[str]],
    packages: Sequence[str | os.PathLike[str]],
    rules: Sequence[
        tuple[
            str,
            Sequence[str],
            Sequence[str],
            Sequence[str],
            Sequence[str],
            Sequence[str],
        ]
    ],
) -> tuple[
    list[tuple[int, Path, int, str, str, str, int, list[tuple[str, Path, int]]]],
    list[tuple[int, str, bool]],
    list[tuple[int, str, bool]],
    tuple[Path, int] | None,
    list[tuple[Path, int | None, str]],
    list[tuple[int, int, int, list[str]]],
    list[str],
]: ...
