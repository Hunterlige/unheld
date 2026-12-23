"""Parse a tree of Python sources with the standard library, and do nothing else."""

import ast
import sys
from pathlib import Path

for path in Path(sys.argv[1]).rglob("*.py"):
    ast.parse(path.read_bytes())
