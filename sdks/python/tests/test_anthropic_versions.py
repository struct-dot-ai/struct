"""Runs test_anthropic_own_spans.py on releases of ``anthropic`` that make spans of their own. The locked one doesn't."""

import subprocess
from pathlib import Path

import pytest


@pytest.mark.parametrize("version", ["1.14.0", "2.25.0"])
def test_a_call_counts_once_next_to_the_packages_own_spans(version: str) -> None:
    command = ["uv", "run", "--isolated", "--locked", "--with", f"anthropic=={version}"]
    command += ["pytest", "-q", "-p", "no:cacheprovider", "tests/test_anthropic_own_spans.py"]
    run = subprocess.run(command, cwd=Path(__file__).parents[1], capture_output=True, text=True)
    assert run.returncode == 0, run.stdout[-4000:] + run.stderr[-1000:]
