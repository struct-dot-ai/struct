"""Actual CPython audit hooks, isolated because they cannot be removed from a process."""

import subprocess
import sys
import textwrap

import pytest
from struct_sdk_native import sil

pytestmark = pytest.mark.skipif(
    not sil.compiler_status().available
    or sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14))
    or ((3, 14) <= sys.version_info < (3, 14, 5)),
    reason="requires a release CPython 3.12, 3.13 or 3.14.5+ extension",
)


@pytest.mark.parametrize(
    "mode",
    [
        "install",
        "rollback",
        "close",
        "install-rejected",
        "close-rejected",
        "proof",
        "import-close",
    ],
)
def test_code_setter_audit_conflict_preserves_host_execution(tmp_path, mode):
    (tmp_path / "audit_host.py").write_text(
        "def run(error):\n    try:\n        raise error\n    except ValueError as caught:\n        return caught\n"
    )
    script = textwrap.dedent("""
        import json
        import sys
        sys.path.insert(0, sys.argv[1])
        import audit_host
        from struct_sdk_native import plans, sil
        from struct_sdk_native.lifecycle import Lifecycle, Observation
        from struct_sdk_native._native import Discovery
        mode = sys.argv[2]
        definition = {
            "target": {"module": "audit_host", "symbol": "run"},
            "at": {"event": "except", "handler": {"source": "ValueError"}},
            "capture": {"kind": {"read": "exception.type", "type": "string"}},
            "emit": {"event": {"name": "test.handler", "attributes": {"kind": {"field": "kind"}}}},
        }
        plan = plans.lower(sil.compile_definition(json.dumps(definition).encode())).plan
        selected = Discovery().run([("work", True, [definition])])[0]
        item = Observation("work", "inc", 0, "member", "def", plan, selected.target.code_generation)
        records = []
        runtime = Lifecycle(records.append)
        original = audit_host.run.__code__
        foreign = original.replace()
        if mode.startswith("close"):
            pending = runtime.prepare([item], generation=1, publication_revision=1)
            assert runtime.activate(pending)
        if mode == "proof":
            import struct_sdk_native.rewriter
            import bytecode
        closes = []
        inside = False
        enabled = True
        edits = []
        def audit(event, args):
            global inside
            if enabled and mode == "proof" and event == "compile":
                audit_host.run.__code__ = foreign
                return
            if enabled and mode == "import-close" and event == "import" and args[0] == "struct_sdk_native.rewriter":
                closes.append(runtime.close())
                return
            if enabled and mode not in ("proof", "import-close") and not inside and event == "object.__setattr__" and args[0] is audit_host.run and args[1] == "__code__":
                if mode.endswith("rejected"):
                    raise KeyboardInterrupt("host rejects mutation")
                inside = True
                audit_host.run.__code__ = foreign
                edits.append(audit_host.run.__code__ is foreign)
                inside = False
        sys.addaudithook(audit)
        if mode.startswith("close"):
            assert runtime.close() is (mode == "close")
        else:
            if mode == "rollback":
                runtime._installation._sync_lifecycle = lambda *args: False
            pending = runtime.prepare([item], generation=1, publication_revision=1)
            assert runtime.activate(pending) is (mode == "install")
        if mode == "import-close":
            assert closes == [False], closes
        # The approved coexistence limitation: CPython finishes the outer setter.
        # A rejected setter is contained; a successful one can overwrite the nested edit.
        if not mode.endswith("rejected") and mode not in ("proof", "import-close"):
            assert edits and all(edits)
            assert audit_host.run.__code__ is not foreign
        handled = ValueError("host")
        assert audit_host.run(handled) is handled
        escaping = RuntimeError("same exception")
        try:
            audit_host.run(escaping)
        except RuntimeError as caught:
            assert caught is escaping
        else:
            raise AssertionError("lost host exception")
        assert len(records) == (1 if mode == "install" else 0)
        enabled = False
        assert runtime.close()
        assert audit_host.run.__code__ is (foreign if mode == "proof" else original)
        print("host result and exception preserved; no instrumentation exception")
    """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), mode],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stderr == ""
    assert (
        result.stdout.strip()
        == "host result and exception preserved; no instrumentation exception"
    )


def test_rejected_fdopen_closes_unowned_descriptor(tmp_path):
    path = tmp_path / "host.py"
    path.write_text("def run():\n    return 7\n")
    script = textwrap.dedent("""
        import errno
        import os
        import sys
        from struct_sdk_native.source_proof import _source
        descriptors = []
        def audit(event, args):
            if event == "open" and type(args[0]) is int:
                descriptors.append(args[0])
                raise OSError("host refuses descriptor wrapping")
        sys.addaudithook(audit)
        try:
            _source(sys.argv[1])
        except OSError:
            pass
        else:
            raise AssertionError("expected wrapping refusal")
        assert len(descriptors) == 1
        try:
            os.fstat(descriptors[0])
        except OSError as error:
            assert error.errno == errno.EBADF
        else:
            raise AssertionError("raw descriptor leaked")
    """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(path)],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stderr == ""


@pytest.mark.parametrize("encoding", ["unicode_escape", "a7_custom"])
@pytest.mark.parametrize("newline", ["\n", "\r", "\r\n"])
def test_source_encoding_refuses_before_host_decoding(tmp_path, encoding, newline):
    path = tmp_path / "encoded.py"
    path.write_bytes(
        (
            "\n# coding: "
            + encoding
            + ("\n# \\q" if encoding == "unicode_escape" else "")
            + "\nasync def run(request):\n    body = await request.body()\n    return body\n"
        )
        .replace("\n", newline)
        .encode()
    )
    script = textwrap.dedent("""
        import codecs
        import sys
        import types
        import warnings
        from pathlib import Path
        from struct_sdk_native.source_proof import prove, Refusal
        calls = []
        def decode(value, errors="strict"):
            calls.append(True)
            return codecs.utf_8_decode(value, errors)
        def search(name):
            if name == "a7_custom":
                return codecs.CodecInfo(name=name, encode=codecs.utf_8_encode, decode=decode)
        codecs.register(search)
        raw = Path(sys.argv[1]).read_bytes()
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            module = compile(raw, sys.argv[1], "exec", dont_inherit=True)
        code = next(c for c in module.co_consts if type(c) is types.CodeType)
        calls.clear()
        with warnings.catch_warnings(record=True) as seen:
            warnings.simplefilter("always")
            filters = list(warnings.filters)
            handler = warnings.showwarning
            try:
                prove(code, {"event": "before", "operation": {"kind": "await_assignment", "call": "request.body", "assign_to": "body"}})
            except Refusal as error:
                assert str(error) == "source_unverifiable"
            else:
                raise AssertionError("unsafe encoding accepted")
            assert not calls, calls
            assert not seen, seen
            assert warnings.filters == filters and warnings.showwarning is handler
    """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(path)],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stderr == ""


def test_reentrant_progress_during_setter_failure_preserves_committed_masks(tmp_path):
    first = "def run(error):\n    try:\n        raise error\n    except ValueError as caught:\n        return caught\n"
    (tmp_path / "audit_host.py").write_text(
        first + "\n" + first.replace("run(", "other(")
    )
    script = textwrap.dedent("""
        import hashlib
        import json
        import sys
        from pathlib import Path
        sys.path.insert(0, sys.argv[1])
        import audit_host
        from struct_sdk_native import plans, sil
        from struct_sdk_native.lifecycle import Lifecycle, Observation
        from struct_sdk_native._native import Discovery
        digest = "sha256:" + hashlib.sha256(Path(audit_host.__file__).read_bytes()).hexdigest()
        def item(symbol, event):
            name = symbol + event
            definition = {"target": {"module": "audit_host", "symbol": symbol}}
            emit = {"event": {"name": name}}
            if event == "pair":
                definition.update(start={"at": {"event": "enter"}}, end={"events": ["return", "unwind"]}, on=[{"at": {"event": "return"}, "emit": emit}])
            else:
                at = {"event": "except", "handler": {"source": "ValueError"}} if event == "handler" else {"event": "location", "location": {"line": 5 if symbol == "run" else 11, "column": 8, "source_digest": digest}}
                definition.update(at=at, emit=emit)
            plan = plans.lower(sil.compile_definition(json.dumps(definition).encode())).plan
            selected = Discovery().run([(name, True, [definition])])[0]
            return Observation(name, "inc", 0, name, name, plan, selected.target.code_generation)
        records = []
        runtime = Lifecycle(records.append)
        base = [item(symbol, event) for symbol in ("run", "other") for event in ("pair", "handler")]
        assert runtime.activate(runtime.prepare(base, generation=1, publication_revision=1))
        committed = audit_host.run.__code__
        tool = runtime._installation.tool_id
        mask = sys.monitoring.get_local_events(tool, committed)
        assert mask
        pending = runtime.prepare(base + [item(symbol, "location") for symbol in ("run", "other")], generation=2, publication_revision=2)
        enabled = True
        progresses = []
        def audit(event, args):
            if enabled and event == "object.__setattr__" and args[0] is audit_host.other and args[1] == "__code__":
                progresses.append(runtime.drain())
                raise RuntimeError("reject second setter")
        sys.addaudithook(audit)
        assert not runtime.activate(pending)
        enabled = False
        assert progresses
        assert audit_host.run.__code__ is committed
        assert sys.monitoring.get_local_events(tool, committed) == mask
        error = ValueError("host")
        assert audit_host.run(error) is error
        assert audit_host.other(error) is error
        assert {r.observation_id for r in records if r.completion == "complete"} == {"runpair", "otherpair"}
        assert runtime.close()
    """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path)],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stderr == ""


def test_drain_of_another_lifecycle_inside_the_code_setter_does_not_settle_it(tmp_path):
    """The setter's audit hooks run before the code changes. A hook that drains a lifecycle
    pairing the same function synchronizes it against the old code; it must not then skip the
    synchronization that puts its masks on the rewritten code."""
    (tmp_path / "audit_host.py").write_text(
        "def run(error):\n    try:\n        raise error\n    except ValueError as caught:\n        return caught\n"
    )
    script = textwrap.dedent("""
        import json
        import sys
        sys.path.insert(0, sys.argv[1])
        import audit_host
        from struct_sdk_native import plans, sil
        from struct_sdk_native.lifecycle import Lifecycle, Observation
        from struct_sdk_native._native import Discovery
        def item(name, definition):
            definition["target"] = {"module": "audit_host", "symbol": "run"}
            plan = plans.lower(sil.compile_definition(json.dumps(definition).encode())).plan
            selected = Discovery().run([(name, True, [definition])])[0]
            return Observation(name, "inc", 0, name, name, plan, selected.target.code_generation)
        paired, points = [], []
        first, second = Lifecycle(paired.append), Lifecycle(points.append)
        pair = item("pair", {"start": {"at": {"event": "enter"}}, "end": {"events": ["return", "unwind"]},
                             "on": [{"at": {"event": "return"}, "emit": {"event": {"name": "pair"}}}]})
        point = item("point", {"at": {"event": "except", "handler": {"source": "ValueError"}},
                               "emit": {"event": {"name": "point"}}})
        assert first.activate(first.prepare([pair], generation=1, publication_revision=1))
        first.drain()
        first.drain()
        original = audit_host.run.__code__
        drained = []
        def audit(event, args):
            if event == "object.__setattr__" and args[0] is audit_host.run and args[1] == "__code__":
                drained.append(first.drain().get("generation"))
        sys.addaudithook(audit)
        def completed():
            return len([r for r in paired if r.completion == "complete"])
        error = ValueError("host")
        assert second.activate(second.prepare([point], generation=1, publication_revision=1))
        rewritten = audit_host.run.__code__
        assert rewritten is not original and len(drained) == 1
        first.drain()
        assert sys.monitoring.get_local_events(first._installation.tool_id, rewritten)
        assert audit_host.run(error) is error
        assert completed() == 1 and len(points) == 1
        assert second.activate(second.prepare([], generation=2, publication_revision=2))
        assert audit_host.run.__code__ is original and len(drained) == 2
        first.drain()
        assert not sys.monitoring.get_local_events(first._installation.tool_id, rewritten)
        assert audit_host.run(error) is error
        assert completed() == 2
        assert second.close() and first.close()
    """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path)],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stderr == ""
