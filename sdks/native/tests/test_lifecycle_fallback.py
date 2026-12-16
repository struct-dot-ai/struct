"""Lifecycle imports stay inert and a missing native wheel cannot affect the host."""

import subprocess
import sys
import textwrap


def test_missing_extension_refuses_silently(monkeypatch, capsys):
    from struct_sdk_native import lifecycle

    def unavailable(_):
        raise ImportError("fallback wheel")

    monkeypatch.setattr(lifecycle, "import_module", unavailable)
    runtime = lifecycle.Lifecycle(lambda _: None)
    assert runtime.reason == "unsupported_capability"
    assert runtime.prepare([], generation=1, publication_revision=1) is None
    assert runtime.stop("work", "inc", 1) == 0
    assert runtime.stop_owner("overlay", 1) == 0
    assert runtime.expire() == 0
    assert runtime.drain() == {}
    assert runtime.request_time_ns() is None
    assert runtime.faults == 0
    with lifecycle.suppress_capture():
        assert runtime.shutdown(0).cleanup_complete
    assert runtime.close()
    assert capsys.readouterr() == ("", "")


def test_import_does_not_load_native_code_or_server_compiler():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, struct_sdk_native.lifecycle; assert 'struct_sdk_native._native' not in sys.modules; assert 'struct_sdk_native.sil' not in sys.modules",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    assert (result.stdout, result.stderr) == ("", "")


def test_fork_registry_keeps_one_callback_and_only_live_owners():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            textwrap.dedent("""
            import gc, os, weakref
            callbacks = []
            os.register_at_fork = lambda **kw: callbacks.extend(kw.values())
            from struct_sdk_native import lifecycle
            def unavailable(_):
                raise ImportError("fallback")
            lifecycle.import_module = unavailable
            owners = []
            for _ in range(1000):
                runtime = lifecycle.Lifecycle(lambda _: None)
                owners.append(weakref.ref(runtime))
                assert runtime.shutdown(0).cleanup_complete
            del runtime
            gc.collect()
            assert all(owner() is None for owner in owners)
            owned = [callback for callback in callbacks if callback.__module__ == lifecycle.__name__]
            assert len(owned) == 1, len(owned)
            assert len(lifecycle._fork_owners) == 0
            owned[0]()
        """),
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert result.returncode == 0, result.stderr
    assert (result.stdout, result.stderr) == ("", "")
