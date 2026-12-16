"""The fork guard (`native/delivery-core/src/fork.rs`, `native/src/fork.rs`): every fork moves the generation, and nothing reads the PID.

A `pthread_atfork` child handler replaces the `getpid` call each native owner used to make. The
fork gate in the SDK's `test_observation_fork_gate_native.py` cannot tell the two apart, because
both refuse every fork it makes; these tests pin what only the generation does.
"""

import json
import os
import re
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

NATIVE = Path(__file__).parents[1] / "native"
NATIVE_SOURCES = [NATIVE / "src", NATIVE / "delivery-core" / "src", NATIVE / "ruby-ext" / "src"]


def _surface():
    try:
        import struct_sdk_native._native as native
    except ImportError:
        native = None
    if native is None or not hasattr(native, "_adapter_fork_generation"):
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
            pytest.fail("needs the compiled module built with the adapter-test-surface feature")
        pytest.skip("needs the compiled module built with the adapter-test-surface feature")
    return native


def test_no_native_source_reads_the_process_id():
    """`getpid` per check is what the guard removed; a new call would bring it back unseen."""
    offenders = [
        f"{path.relative_to(NATIVE)}:{number}"
        for root in NATIVE_SOURCES
        for path in sorted(root.rglob("*.rs"))
        for number, line in enumerate(path.read_text().splitlines(), 1)
        if re.search(r"\bprocess::id\b|\bgetpid\b", line) and not line.lstrip().startswith("//")
    ]
    assert offenders == []


@pytest.mark.parametrize("how", ["c_fork", "os_fork"])
def test_every_fork_moves_the_generation_in_the_child_only(how):
    """A fork made by C code runs no Python fork hook, and still moves the generation by one.

    Only a child CPython repaired (`os.fork`) runs the module's after-in-child hook, so only it is
    marked repaired; the C-forked child is not, and would count its refusals `fork_unrepaired`.

    Runs in a fresh single-threaded process: a child forked from C is never repaired by CPython,
    so it makes only C calls that keep the GIL (`ctypes.PyDLL`) and then exits.
    """
    _surface()
    script = textwrap.dedent(
        f"""
        import ctypes, json, os, sys
        import struct_sdk_native._native as native
        libc = ctypes.PyDLL(None)
        libc.write.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_size_t]
        hooks = []
        os.register_at_fork(after_in_child=lambda: hooks.append(1))
        parent = native._adapter_fork_generation()
        read_fd, write_fd = os.pipe()
        pid = libc.fork() if {how!r} == "c_fork" else os.fork()
        if pid == 0:
            data = json.dumps([native._adapter_fork_generation(), len(hooks),
                               native.fork_counts(), native._adapter_fork_repaired()]).encode()
            libc.write(write_fd, data, len(data))
            os._exit(0)
        os.close(write_fd)
        _, status = os.waitpid(pid, 0)
        child, child_hooks, refused, repaired = json.loads(os.read(read_fd, 4096))
        print(json.dumps(dict(parent=parent, child=child, after=native._adapter_fork_generation(),
                              hooks=child_hooks, refused=refused, status=status,
                              repaired=repaired, parent_repaired=native._adapter_fork_repaired())))
        """
    )
    completed = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60, check=False
    )
    assert completed.returncode == 0, completed.stderr[-2000:]
    result = json.loads(completed.stdout.strip().splitlines()[-1])
    assert result["status"] == 0
    assert result["child"] == result["parent"] + 1
    assert result["after"] == result["parent"]
    # Only os.fork runs Python's hooks; the generation moved either way.
    assert result["hooks"] == (0 if how == "c_fork" else 1)
    assert result["refused"] == dict.fromkeys(
        ("fork_unarmed", "fork_unrepaired", "fork_rearming", "fork_rearm_failed"), 0
    )
    assert result["repaired"] == (how == "os_fork")
    assert result["parent_repaired"]


def test_a_repair_hook_that_cannot_be_registered_leaves_the_module_importable():
    """The hook only tells repaired children from unrepaired ones: without it the module still
    imports, and an `os.fork()` child reads as unrepaired."""
    _surface()
    script = textwrap.dedent(
        """
        import json, os
        register = os.register_at_fork
        def refuse(**hooks):
            if getattr(hooks.get("after_in_child"), "__name__", "") == "_forked_and_repaired":
                raise RuntimeError("no fork hook for the native module")
            register(**hooks)
        os.register_at_fork = refuse
        import struct_sdk_native._native as native
        read_fd, write_fd = os.pipe()
        pid = os.fork()
        if pid == 0:
            os.write(write_fd, json.dumps(native._adapter_fork_repaired()).encode())
            os._exit(0)
        os.close(write_fd)
        os.waitpid(pid, 0)
        print(json.dumps([native._adapter_fork_repaired(), json.loads(os.read(read_fd, 64))]))
        """
    )
    completed = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60, check=False
    )
    assert completed.returncode == 0, completed.stderr[-2000:]
    assert json.loads(completed.stdout.strip().splitlines()[-1]) == [True, False]


def test_without_the_fork_handler_nothing_arms():
    """If `pthread_atfork` registration failed, no owner may be created: a child could not tell it
    from its parent's. Lifecycle monitors refuse with `unsupported_capability`, the event queue
    with `ValueError`, and the lifecycle reports the capability missing instead of capturing.
    Each owner is built first with the handler in place, so only the guard differs."""
    _surface()
    script = textwrap.dedent(
        """
        import json
        import struct_sdk_native._native as native
        from struct_sdk_native import lifecycle
        document = json.dumps(dict(resource=[], schema_url="", record_bytes=8192,
                                   batch_records=16, batch_bytes=65536, delay=1.0)).encode()

        def build():
            try:
                native.LifecycleMonitor(lambda record: None, 16, 1 << 20, 10, 1 << 20)
                monitor = "built"
            except ValueError as error:
                monitor = error.args[0]
            try:
                native.ObservationEvents(native.EventExportBudget(1, 1 << 20), lambda: None, document)
                events = "built"
            except ValueError as error:
                events = type(error).__name__
            return monitor, events

        guarded = build()
        native._adapter_set_fork_guarded(False)
        unguarded = build()
        runtime = lifecycle.Lifecycle(lambda record: None)
        print(json.dumps([guarded, unguarded, runtime.reason]))
        """
    )
    completed = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60, check=False
    )
    assert completed.returncode == 0, completed.stderr[-2000:]
    guarded, unguarded, reason = json.loads(completed.stdout.strip().splitlines()[-1])
    assert guarded == ["built", "built"]
    assert unguarded == ["unsupported_capability", "ValueError"]
    assert reason == "unsupported_capability"
