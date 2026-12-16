"""Real CPython bytecode assembly, independently of native reads/lifetime dispatch."""

import asyncio
import contextvars
import dis
import hashlib
import sys

import pytest
from struct_sdk_native.rewriter import Patch, insert
from struct_sdk_native.source_proof import Refusal, prove

pytestmark = pytest.mark.skipif(
    sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14))
    or ((3, 14) <= sys.version_info < (3, 14, 5)),
    reason="CPython 3.12, 3.13 and 3.14.5+ insertion",
)


def app(tmp_path, source):
    filename = tmp_path / "app.py"
    filename.write_text(source)
    namespace = {}
    exec(compile(source, str(filename), "exec", dont_inherit=True), namespace)  # noqa: S102 — fixed synthetic host
    return namespace["run"]


def test_a_finally_location_fires_on_the_normal_and_the_exceptional_path(tmp_path):
    source = "def run(x, f):\n    try:\n        y = f()\n    finally:\n        z = x + y\n    return z\n"
    function = app(tmp_path, source)
    original = function.__code__
    seen = []

    def callback(code, event, selector):
        seen.append(event)

    proof = prove(
        original,
        {
            "event": "location",
            "location": {
                "line": 5,
                "column": 8,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
    )
    function.__code__ = insert(original, {"finally": proof}, callback)
    assert function(1, lambda: 2) == 3
    assert seen == ["location"]

    def fail():
        raise LookupError("host")

    # `y` was never bound, so the body raises UnboundLocalError after the point fires.
    with pytest.raises(UnboundLocalError):
        function(1, fail)
    assert seen == ["location", "location"]


def test_a_location_at_pass_has_its_entry_and_fires_once(tmp_path):
    # `pass` compiles to its own `NOP`: the statement's only instruction, not padding.
    source = "def run():\n    pass\n    value = 1\n    return value\n"
    function = app(tmp_path, source)
    original = function.__code__
    seen = []
    proof = prove(
        original,
        {
            "event": "location",
            "location": {
                "line": 2,
                "column": 4,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
    )
    assert len(proof.offsets) == 1
    function.__code__ = insert(
        original, {"pass": proof}, lambda code, event, selector: seen.append(event)
    )
    assert function() == 1
    assert function() == 1
    assert seen == ["location", "location"]


def test_handler_point_preserves_handled_exception_and_result(tmp_path):
    function = app(
        tmp_path,
        "def run(error):\n    try:\n        raise error\n    except ValueError as caught:\n        return caught\n",
    )
    original = function.__code__
    seen = []

    def callback(code, event, selector):
        seen.append((code, event, sys.exception()))

    proof = prove(original, {"event": "except", "handler": {"source": "ValueError"}})
    function.__code__ = insert(original, {"handler": proof}, callback)
    error = ValueError("host")
    assert function(error) is error
    assert seen == [(original, "except", error)]
    assert sys.exception() is None


def test_await_points_skip_after_on_error_and_preserve_context(tmp_path):
    function = app(
        tmp_path,
        "async def run(request):\n    body = await request.body()\n    return body\n",
    )
    original = function.__code__
    context = contextvars.ContextVar("host", default="host")
    seen = []

    def callback(code, event, selector):
        seen.append((event, context.get()))

    points = {
        event: prove(
            original,
            {
                "event": event,
                "operation": {
                    "kind": "await_assignment",
                    "call": "request.body",
                    "assign_to": "body",
                },
            },
        )
        for event in ("before", "after")
    }
    function.__code__ = insert(original, points, callback)
    result = object()
    error = RuntimeError("host")

    class Request:
        async def body(self):
            await asyncio.sleep(0)
            if failing:
                raise error
            return result

    failing = False
    assert asyncio.run(function(Request())) is result
    assert seen == [("before", "host"), ("after", "host")]
    failing = True
    with pytest.raises(RuntimeError) as caught:
        asyncio.run(function(Request()))
    assert caught.value is error
    assert seen[-1] == ("before", "host")
    assert len(seen) == 3


def test_loop_jump_runs_selected_point_each_iteration(tmp_path):
    source = "def run(n):\n    total = 0\n    for value in range(n):\n        total += value\n    return total\n"
    function = app(tmp_path, source)
    original = function.__code__
    seen = []
    proof = prove(
        original,
        {
            "event": "location",
            "location": {
                "line": 4,
                "column": 8,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
    )
    function.__code__ = insert(original, {"loop": proof}, lambda *a: seen.append(1))
    assert function(5) == 10
    assert len(seen) == 5


def test_undo_preserves_foreign_equal_content_code(tmp_path):
    function = app(tmp_path, "def run():\n    return 1\n")
    original = function.__code__
    rewritten = original.replace()
    function.__code__ = rewritten
    patch = Patch(function, original, original, rewritten, frozenset())
    foreign = rewritten.replace()
    function.__code__ = foreign
    assert patch.undo()
    assert function.__code__ is foreign
    function.__code__ = rewritten
    assert patch.undo()
    assert function.__code__ is original


def test_duplicated_finally_statement_fires_on_both_paths(tmp_path):
    source = "def run(error=None):\n    try:\n        if error:\n            raise error\n    finally:\n        value = 7\n    return value\n"
    function = app(tmp_path, source)
    original = function.__code__
    proof = prove(
        original,
        {
            "event": "location",
            "location": {
                "line": 6,
                "column": 8,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
    )
    seen = []
    function.__code__ = insert(original, {"finally": proof}, lambda *a: seen.append(1))
    assert function() == 7
    error = ValueError("host")
    with pytest.raises(ValueError) as caught:
        function(error)
    assert caught.value is error
    assert seen == [1, 1]


def test_after_await_in_a_finally_fires_once_on_each_path(tmp_path):
    # The separate-lines counterpart of the fused case the prover refuses: both copies of the
    # finally body store plainly, and the point fires once per successful assignment, including on
    # the exceptional path before its UnboundLocalError. On 3.13 `bytecode` alone would renumber
    # this function's locals (`copy, body, y`); the rewrite keeps the original layout.
    source = (
        "async def run(request, f):\n    try:\n        y = f()\n    finally:\n"
        "        body = await request.body()\n        copy = y\n    return copy, body\n"
    )
    function = app(tmp_path, source)
    original = function.__code__
    proof = prove(
        original,
        {
            "event": "after",
            "operation": {
                "kind": "await_assignment",
                "call": "request.body",
                "assign_to": "body",
            },
        },
    )
    assert len(proof.offsets) == 2
    seen = []
    function.__code__ = insert(original, {"after": proof}, lambda *a: seen.append(1))
    assert (
        function.__code__.co_varnames
        == original.co_varnames
        == ("request", "f", "y", "body", "copy")
    )

    class Request:
        async def body(self):
            return "result"

    assert asyncio.run(function(Request(), lambda: 5)) == (5, "result")
    assert seen == [1]

    def fail():
        raise LookupError("host")

    with pytest.raises(UnboundLocalError) as caught:
        asyncio.run(function(Request(), fail))
    assert isinstance(caught.value.__context__, LookupError)
    assert seen == [1, 1]


def test_a_local_bound_only_in_a_handler_keeps_its_slot(tmp_path):
    # Staging's worker shape: `bytecode` numbers locals by first use, and a handler's code is
    # placed after the rest of the function, so `exc` and `deferred`, bound only there, would
    # come back after `committed` (on 3.12 and 3.13 alike). Native's prepared slots would then
    # read the wrong locals, so `insert` refused with `source_unverifiable` and every Observation
    # in the slice stayed uninstalled. Seeding the converter with `co_varnames` keeps the layout.
    source = (
        "class CapacityError(Exception):\n    pass\n\n\n"
        "async def run(claim, evaluate, commit, release):\n"
        "    try:\n"
        "        outcome = await evaluate(claim)\n"
        "    except CapacityError as exc:\n"
        "        deferred = True\n"
        "        await release(claim)\n"
        "        return deferred, exc\n"
        "    committed = await commit(outcome)\n"
        "    return committed\n"
    )
    function = app(tmp_path, source)
    original = function.__code__
    assert original.co_varnames == (
        "claim", "evaluate", "commit", "release", "outcome", "exc", "deferred", "committed"
    )
    points = {
        "except": prove(
            original, {"event": "except", "handler": {"source": "CapacityError"}}
        ),
        "after": prove(
            original,
            {
                "event": "after",
                "operation": {
                    "kind": "await_assignment",
                    "call": "commit",
                    "assign_to": "committed",
                },
            },
        ),
    }
    seen = []
    function.__code__ = insert(original, points, lambda code, event, selector: seen.append(event))
    assert function.__code__.co_varnames == original.co_varnames
    assert function.__code__.co_nlocals == original.co_nlocals

    async def evaluate(claim):
        if claim == "full":
            raise function.__globals__["CapacityError"](claim)
        return claim + "!"

    async def commit(outcome):
        return outcome.upper()

    released = []

    async def release(claim):
        released.append(claim)

    assert asyncio.run(function("go", evaluate, commit, release)) == "GO!"
    assert seen == ["after"]
    deferred, caught = asyncio.run(function("full", evaluate, commit, release))
    assert deferred is True and caught.args == ("full",) and released == ["full"]
    assert seen == ["after", "except"]


@pytest.mark.parametrize(
    ("failure", "refused"),
    [
        # `bytecode`'s own convergence failure: this function can't be rewritten.
        (RuntimeError("compute_jumps() failed to converge"), True),
        # An allocation failure says nothing lasting: the whole change fails and is retried.
        (MemoryError(), False),
    ],
)
def test_only_an_assembler_validation_failure_refuses_the_function(
    tmp_path, monkeypatch, failure, refused
):
    from bytecode.concrete import _ConvertBytecodeToConcrete
    from struct_sdk_native.source_proof import Refusal

    def fail(*args, **kwargs):
        raise failure

    monkeypatch.setattr(_ConvertBytecodeToConcrete, "to_concrete_bytecode", fail)
    original = app(tmp_path, "def run():\n    return 1\n").__code__
    with pytest.raises(Refusal if refused else type(failure)) as caught:
        insert(original, {}, None)
    assert type(caught.value) is (Refusal if refused else type(failure))
    if refused:
        assert caught.value.args == ("source_unverifiable",)


def test_a_failure_building_the_code_object_is_never_a_refusal(tmp_path, monkeypatch):
    # Building the code object runs the host's `code.__new__` audit hooks: what one raises (here
    # a `RuntimeError`, the type a convergence failure has) passes through, never `Refusal`.
    from bytecode.concrete import ConcreteBytecode

    def audited(*args, **kwargs):
        raise RuntimeError("audit hook refused code.__new__")

    monkeypatch.setattr(ConcreteBytecode, "to_code", audited)
    original = app(tmp_path, "def run():\n    return 1\n").__code__
    with pytest.raises(RuntimeError, match="audit hook"):
        insert(original, {}, None)


def test_an_unchanged_function_reassembles_byte_for_byte(tmp_path):
    source = (
        "async def run(request, f):\n    try:\n        y = f()\n    finally:\n"
        "        body = await request.body()\n        copy = y\n    return copy, body\n"
    )
    original = app(tmp_path, source).__code__
    rewritten = insert(original, {}, None)
    assert rewritten.co_code == original.co_code
    assert rewritten.co_varnames == original.co_varnames
    assert rewritten.co_exceptiontable == original.co_exceptiontable


def test_after_await_does_not_fire_on_branch_that_skips_assignment(tmp_path):
    function = app(
        tmp_path,
        "async def run(request, do_work):\n    if do_work:\n        body = await request.body()\n    return 7\n",
    )
    original = function.__code__
    proof = prove(
        original,
        {
            "event": "after",
            "operation": {
                "kind": "await_assignment",
                "call": "request.body",
                "assign_to": "body",
            },
        },
    )
    seen = []
    function.__code__ = insert(original, {"after": proof}, lambda *a: seen.append(1))

    class Request:
        async def body(self):
            return "result"

    assert asyncio.run(function(Request(), False)) == 7
    assert seen == []
    assert asyncio.run(function(Request(), True)) == 7
    assert seen == [1]


@pytest.mark.parametrize(
    "statement,event",
    [
        ("body = (\n        await request.body()\n    )", "before"),
        ("body = (\n        request.body()\n    )", "location"),
    ],
)
def test_multiline_point_precedes_expression_evaluation(tmp_path, statement, event):
    source = (
        ("async " if event == "before" else "")
        + "def run(request):\n    "
        + statement
        + "\n    return body\n"
    )
    function = app(tmp_path, source)
    at = {"event": event}
    if event == "before":
        at["operation"] = {
            "kind": "await_assignment",
            "call": "request.body",
            "assign_to": "body",
        }
    else:
        at["location"] = {
            "line": 2,
            "column": 4,
            "source_digest": "sha256:" + hashlib.sha256(source.encode()).hexdigest(),
        }
    seen = []
    original = function.__code__
    function.__code__ = insert(
        original, {"point": prove(original, at)}, lambda *a: seen.append("point")
    )

    class Request:
        def body(self):
            seen.append("factory")
            raise ValueError("host")

    with pytest.raises(ValueError):
        if event == "before":
            asyncio.run(function(Request()))
        else:
            function(Request())
    assert seen == ["point", "factory"]


def test_elided_statement_cannot_borrow_following_same_line_mapping(tmp_path):
    from struct_sdk_native.source_proof import Refusal

    source = 'def run():\n    "documentation"; value = 7\n    return value\n'
    function = app(tmp_path, source)
    with pytest.raises(Refusal, match="source_unverifiable"):
        prove(
            function.__code__,
            {
                "event": "location",
                "location": {
                    "line": 2,
                    "column": 4,
                    "source_digest": "sha256:"
                    + hashlib.sha256(source.encode()).hexdigest(),
                },
            },
        )


@pytest.mark.parametrize(
    "declaration",
    [
        "def inner():\n            return 0",
        "def inner():\n            return caught",
        "class Inner:\n            pass",
    ],
)
@pytest.mark.parametrize("raises", [False, True])
def test_handler_entry_precedes_decorator_factory(tmp_path, declaration, raises):
    source = (
        "def run(error, decorate):\n    try:\n        raise error\n    except ValueError as caught:\n        @decorate()\n        "
        + declaration
        + "\n        return caught\n"
    )
    function = app(tmp_path, source)
    original = function.__code__
    seen = []
    handled = ValueError("handled")
    failure = RuntimeError("decorator factory")

    def decorate():
        seen.append(("decorate", sys.exception()))
        if raises:
            raise failure
        return lambda value: value

    def callback(code, event, selector):
        seen.append(("handler", sys.exception()))

    proof = prove(original, {"event": "except", "handler": {"source": "ValueError"}})
    function.__code__ = insert(original, {"handler": proof}, callback)
    if raises:
        with pytest.raises(RuntimeError) as caught:
            function(handled, decorate)
        assert caught.value is failure
    else:
        assert function(handled, decorate) is handled
    assert seen == [("handler", handled), ("decorate", handled)]


WHILE_IN_HANDLER = "def run(error, n):\n    try:\n        raise error\n    except ValueError as caught:\n        while n:\n            n -= 1\n        return caught\n"
# The same handler with `n` at local index 302: its load needs an EXTENDED_ARG prefix, and a jump to
# the loop condition lands on that prefix.
WHILE_IN_HANDLER_HIGH_LOCAL = (
    "def run(error, count):\n"
    + "".join(f"    a{index} = {index}\n" for index in range(300))
    + "    n = count\n    try:\n        raise error\n    except ValueError as caught:\n"
    + "        while n:\n            n -= 1\n        return caught\n"
)


@pytest.mark.skipif(
    sys.version_info >= (3, 14), reason="3.14 shares this entry with the loop's back edge"
)
@pytest.mark.parametrize("source", [WHILE_IN_HANDLER, WHILE_IN_HANDLER_HIGH_LOCAL])
def test_handler_entry_fires_once_before_a_while_body(tmp_path, source):
    function = app(tmp_path, source)
    original = function.__code__
    seen = []
    proof = prove(original, {"event": "except", "handler": {"source": "ValueError"}})
    function.__code__ = insert(
        original, {"handler": proof}, lambda *args: seen.append(sys.exception())
    )
    error = ValueError("host")
    assert function(error, 3) is error
    assert seen == [error]


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.12 and 3.13 copy the loop condition"
)
@pytest.mark.parametrize("source", [WHILE_IN_HANDLER, WHILE_IN_HANDLER_HIGH_LOCAL])
def test_a_handler_entry_that_a_loop_jumps_back_to_refuses(tmp_path, source):
    # 3.14 keeps one copy of the condition, so the handler's first body instruction is also the
    # target of the loop's back edge; a probe there would fire on every pass.
    function = app(tmp_path, source)
    condition = source.splitlines().index("        while n:") + 1
    entries = [
        instruction
        for instruction in dis.get_instructions(function.__code__)
        if instruction.is_jump_target and instruction.positions.lineno == condition
    ]
    assert entries
    if source is WHILE_IN_HANDLER_HIGH_LOCAL:
        assert entries[0].opname == "EXTENDED_ARG"
    with pytest.raises(Refusal, match="source_unverifiable"):
        prove(function.__code__, {"event": "except", "handler": {"source": "ValueError"}})


def test_handler_entry_maps_each_duplicated_finally_copy(tmp_path):
    function = app(
        tmp_path,
        "def run(error, fail):\n    try:\n        if fail:\n            raise fail\n    finally:\n        try:\n            raise error\n        except ValueError as caught:\n            seen = caught\n    return seen\n",
    )
    original = function.__code__
    seen = []
    proof = prove(original, {"event": "except", "handler": {"source": "ValueError"}})
    assert len(proof.offsets) == 2
    function.__code__ = insert(
        original, {"handler": proof}, lambda *args: seen.append(sys.exception())
    )
    error = ValueError("handled")
    assert function(error, None) is error
    outer = RuntimeError("outer")
    with pytest.raises(RuntimeError) as raised:
        function(error, outer)
    assert raised.value is outer
    assert seen == [error, error]
