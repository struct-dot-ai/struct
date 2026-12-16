"""Fork gate, part 1: forks while capture and delivery run, each in a fresh process.

The gate itself is ``tests/observation_fork_gate.py``; its docstring says what passes. Each
case runs in its own process because a C-level fork leaves a child CPython never repaired,
and because a preloaded allocator has to be in place before the interpreter starts.
``STRUCT_FORK_GATE_PRELOAD`` names a shared library (for example ``libjemalloc.so.2``) to
run both cases again under ``LD_PRELOAD``.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest
from struct_sdk_native import capability_report

if sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14)) or not capability_report().available:
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("the fork gate requires the compiled CPython 3.12, 3.13 or 3.14 runtime")
    pytest.skip("requires compiled runtime", allow_module_level=True)

_PRELOAD = os.environ.get("STRUCT_FORK_GATE_PRELOAD", "")


@pytest.mark.parametrize("preload", ["", *([_PRELOAD] if _PRELOAD else [])])
@pytest.mark.parametrize("case", ["c_fork", "thread_fork"])
def test_forked_children_refuse_and_count_while_the_parent_loses_nothing(case, preload):
    env = dict(os.environ)
    if preload:
        env["LD_PRELOAD"] = preload
    completed = subprocess.run(
        [sys.executable, "-m", "tests.observation_fork_gate", "--case", case],
        cwd=Path(__file__).parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=600,
        check=False,
    )
    lines = completed.stdout.strip().splitlines()
    assert lines, completed.stderr[-4000:]
    result = json.loads(lines[-1])
    assert result["passed"], result
    assert completed.returncode == 0
    assert result["children_passed"] == result["forks"]
    assert result["parent_delivered"] == result["parent_calls"] > 0
    assert result["preload"] == preload
