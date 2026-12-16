"""Fork re-arm: a repaired child of a live process re-arms, captures and delivers.

The cases are ``tests/observation_rearm_gate.py``; its docstring says what passes. Each runs in
its own process: they fork, and a preloaded allocator has to be in place before the interpreter
starts. ``STRUCT_FORK_GATE_PRELOAD`` names a shared library (for example ``libjemalloc.so.2``) to
run every case again under ``LD_PRELOAD``.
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
        raise RuntimeError("the re-arm gate requires the compiled CPython 3.12, 3.13 or 3.14 runtime")
    pytest.skip("requires compiled runtime", allow_module_level=True)

_PRELOAD = os.environ.get("STRUCT_FORK_GATE_PRELOAD", "")


@pytest.mark.parametrize("preload", ["", *([_PRELOAD] if _PRELOAD else [])])
@pytest.mark.parametrize(
    "case",
    [
        "rearm",
        "thread_fork",
        "grandchild",
        "fork_while_rearming",
        "start_fails",
        "fork_in_span",
        "fork_while_child_builds",
        "shutdown_while_building",
        "withdrawn_before_reconcile",
        "two_sdks",
        "one_of_two_fails",
        "second_configure_fails",
    ],
)
def test_a_forked_child_rearms_and_delivers_its_own_captures(case, preload):
    env = dict(os.environ)
    if preload:
        env["LD_PRELOAD"] = preload
    completed = subprocess.run(
        [
            sys.executable,
            "-W",
            "ignore::DeprecationWarning",
            "-m",
            "tests.observation_rearm_gate",
            "--case",
            case,
        ],
        cwd=Path(__file__).parents[1],
        env=env,
        capture_output=True,
        text=True,
        timeout=600,
        check=False,
    )
    lines = completed.stdout.strip().splitlines()
    assert lines, completed.stderr[-16000:]
    result = json.loads(lines[-1])
    assert result["passed"], result
    assert completed.returncode == 0
