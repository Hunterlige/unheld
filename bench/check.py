"""Check Home Assistant for thread work started under a timeout, which cannot stop it."""

import sys
from pathlib import Path

import unheld

RULE = unheld.Rule(
    "no-thread-under-a-timeout",
    held=unheld.Held("timeout", opened_by=("timeout",)),
    forbids=("HomeAssistant.async_add_executor_job", "asyncio.to_thread"),
)

root = Path(sys.argv[1])
report = unheld.check((root / "homeassistant").rglob("*.py"), root=root, rules=[RULE])
print(len(report.findings), "findings,", len(report.skipped), "files skipped")
