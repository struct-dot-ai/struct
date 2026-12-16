"""Built-in exception reads from real exceptions. No exception method may run."""

import asyncio
import concurrent.futures
import json
import types

import pytest
from adapter_support import MISSING, HostileMethods, called, native, no_customer_code

BLOCKED = (None, "blocked_read", "unknown", 0)


def read_exception(name, exception, declared="str", **options):
    root = f"exception.{name}"
    settings = {"exception": exception, **options}
    with no_customer_code():
        return native._adapter_read(root, [], declared, settings)


class Outer:
    class Inner(Exception):
        pass


class LoudMeta(type):
    def __getattribute__(cls, name):
        called("meta.__getattribute__")
        return super().__getattribute__(name)

    def __instancecheck__(cls, instance):
        called("meta.__instancecheck__")
        return True

    def __subclasscheck__(cls, subclass):
        called("meta.__subclasscheck__")
        return True


class Loud(Exception, metaclass=LoudMeta):
    def __str__(self):
        called("__str__")
        return "x"

    def __repr__(self):
        called("__repr__")
        return "x"

    def __getattribute__(self, name):
        called("__getattribute__")
        return super().__getattribute__(name)

    def __eq__(self, other):
        called("__eq__")
        return False

    def __hash__(self):
        called("__hash__")
        return 1


def make(name, bases=(Exception,), **namespace):
    return type(name, bases, namespace)


@pytest.mark.parametrize(
    ("exception", "expected"),
    [(ValueError("x"), "ValueError"), (KeyError("x"), "KeyError"),
     (json.JSONDecodeError("x", "y", 0), "json.decoder.JSONDecodeError"),
     (Outer.Inner(), f"{__name__}.Outer.Inner"),
     (make("Named", __module__="pkg.errors")(), "pkg.errors.Named"),
     (make("Builtinish", __module__="builtins")(), "Builtinish"),
     (asyncio.CancelledError(), "asyncio.exceptions.CancelledError")],
)  # fmt: skip
def test_the_type_is_module_and_qualified_name(exception, expected):
    assert read_exception("type", exception) == (expected, "valid", "present", 0)


def test_the_type_read_runs_nothing_on_a_hostile_class():
    assert read_exception("type", Loud())[0] == f"{__name__}.Loud"


def test_an_unusable_type_name_is_blocked():
    assert read_exception("type", make("Bad", __module__=123)()) == BLOCKED
    assert read_exception("type", make("Bad", __module__=HostileMethods())()) == BLOCKED
    surrogate = make("Fine")
    surrogate.__qualname__ = "bad\ud800name"
    assert read_exception("type", surrogate()) == BLOCKED


def test_a_type_with_a_deleted_module_reads_its_qualified_name():
    # `type()` only sets `__module__` when the calling globals have a `__name__`.
    source = compile("Made = type('NoModule', (Exception,), {})", "<no name>", "exec")
    namespace: dict = {}
    types.FunctionType(source, namespace)()
    assert "__module__" not in namespace["Made"].__dict__
    assert read_exception("type", namespace["Made"]()) == ("NoModule", "valid", "present", 0)


def test_a_type_name_over_the_limit_is_refused():
    assert read_exception("type", ValueError(), max_string_bytes=3)[1] == "limit_exceeded"
    long_name = make("Y" * 5000, __module__="m")
    assert read_exception("type", long_name())[1] == "limit_exceeded"


def test_a_class_dictionary_over_the_limit_stops_the_type_read():
    large = make("Large", **{f"a{number}": number for number in range(1100)})
    assert read_exception("type", large())[1] == "limit_exceeded"


def test_a_custom_key_in_the_class_dictionary_blocks_the_type_read():
    with_key = make("WithKey", __module__="pkg")
    assert read_exception("type", with_key())[0] == "pkg.WithKey"
    hostile = type("HostileKey", (Exception,), {HostileMethods(): 1, "__module__": "pkg"})
    assert read_exception("type", hostile()) == BLOCKED


class CancelledSubclass(asyncio.CancelledError):
    pass


class CancelledError(Exception):
    pass


@pytest.mark.parametrize(
    ("exception", "expected"),
    [(asyncio.CancelledError(), True), (CancelledSubclass(), True),
     (asyncio.exceptions.CancelledError(), True),
     (concurrent.futures.CancelledError(), False), (CancelledError(), False),
     (ValueError(), False), (KeyboardInterrupt(), False), (GeneratorExit(), False), (Loud(), False)],
)  # fmt: skip
def test_cancellation_recognizes_asyncio_cancelled_error_and_subclasses(exception, expected):
    assert read_exception("is_cancellation", exception, "bool") == (expected, "valid", "present", 0)


def test_a_class_named_cancelled_error_with_an_unreadable_module_is_blocked():
    assert read_exception("is_cancellation", make("CancelledError", __module__=123)(), "bool") == BLOCKED


def test_a_repeating_custom_mro_is_refused_rather_than_walked():
    class Repeats(type):
        def mro(cls):
            return [cls] * 2000 + super().mro()

    class Long(Exception, metaclass=Repeats):
        pass

    assert read_exception("is_cancellation", Long(), "bool") == BLOCKED


def test_a_real_task_cancellation_is_recognized():
    async def victim():
        await asyncio.sleep(60)

    async def main():
        task = asyncio.create_task(victim())
        await asyncio.sleep(0)
        task.cancel()
        try:
            await task
        except asyncio.CancelledError as error:
            return read_exception("is_cancellation", error, "bool")

    assert asyncio.run(main())[0] is True


@pytest.mark.parametrize(
    ("exception", "expected"),
    [(ValueError("boom"), "boom"), (ValueError(), ""), (Exception("日本語 é"), "日本語 é"),
     (RuntimeError(""), ""), (make("Plain")("custom class"), "custom class"),
     (BaseException("base"), "base")],
)  # fmt: skip
def test_a_message_reads_zero_args_or_one_exact_string(exception, expected):
    assert read_exception("message", exception) == (expected, "valid", "present", 0)


class StrSubclass(HostileMethods, str):
    pass


class CustomStr(Exception):
    def __str__(self):
        called("__str__")
        return "custom"


class InheritedCustomStr(CustomStr):
    pass


@pytest.mark.parametrize(
    "exception",
    [ValueError("a", "b"), ValueError(1), ValueError(None), ValueError(HostileMethods()),
     ValueError(StrSubclass("x")), KeyError("x"), OSError(2, "gone"), CustomStr("x"),
     InheritedCustomStr("x"), ValueError("bad\ud800text"), SyntaxError("x"), ImportError("x"),
     Loud("x")],
)  # fmt: skip
def test_every_other_message_is_blocked_and_nothing_runs(exception):
    assert read_exception("message", exception) == BLOCKED


def test_a_message_ignores_a_custom_args_property_and_getattribute():
    class Sneaky(Exception):
        @property
        def args(self):
            called("args")
            return ("other",)

        def __getattribute__(self, name):
            called("__getattribute__")
            return super().__getattribute__(name)

    assert read_exception("message", Sneaky("stored"))[0] == "stored"


def test_a_class_can_point_str_back_at_the_unchanged_method():
    class Restored(CustomStr):
        __str__ = BaseException.__str__

    assert read_exception("message", Restored("stored"))[0] == "stored"


def test_a_message_over_the_limit_is_refused():
    assert read_exception("message", ValueError("x" * 4097))[1] == "limit_exceeded"
    assert read_exception("message", ValueError("x" * 4096))[1] == "valid"


def test_no_exception_at_this_point_is_missing():
    with no_customer_code():
        outcome = native._adapter_read("exception.type", [], "str", {})
    assert outcome == MISSING


def test_an_object_that_is_not_an_exception_is_blocked():
    for name in ("type", "message", "stacktrace"):
        assert read_exception(name, HostileMethods()) == BLOCKED
    assert read_exception("is_cancellation", object(), "bool") == BLOCKED


def raises_from_here():
    def innermost(secret):
        raise ValueError(secret)

    def middle():
        innermost("do not capture")

    middle()


def test_a_stacktrace_has_files_lines_and_functions_and_nothing_else():
    try:
        raises_from_here()
    except ValueError as error:
        caught = error
    text = read_exception("stacktrace", caught)[0]
    lines = text.splitlines()
    assert lines[0] == "Traceback (most recent call last):"
    assert lines[1].endswith(f"in {test_a_stacktrace_has_files_lines_and_functions_and_nothing_else.__name__}")
    assert lines[1].startswith(f'  File "{__file__}", line ')
    assert [line.rsplit(" in ", 1)[1] for line in lines[1:]] == [
        "test_a_stacktrace_has_files_lines_and_functions_and_nothing_else",
        "raises_from_here",
        "middle",
        "innermost",
    ]
    assert "do not capture" not in text
    assert "raise ValueError" not in text
    assert "ValueError" not in text


def test_a_stacktrace_line_number_matches_the_traceback():
    try:
        raises_from_here()
    except ValueError as error:
        caught = error
    entry = caught.__traceback__
    text = read_exception("stacktrace", caught)[0]
    assert f"line {entry.tb_lineno}, in " in text.splitlines()[1]


def deep(depth):
    if depth == 0:
        raise ValueError("deep")
    deep(depth - 1)


def test_a_deep_stacktrace_keeps_the_innermost_frames_and_says_what_it_left_out():
    try:
        deep(30)
    except ValueError as error:
        caught = error
    lines = read_exception("stacktrace", caught)[0].splitlines()
    assert lines[1] == "  [16 earlier frames omitted]"
    assert len(lines) == 2 + 16
    assert all(line.endswith(" in deep") for line in lines[2:])
    # Outermost of the kept frames first: only the last is at the `raise`, one line above the call.
    numbers = [int(line.rsplit(", line ")[1].split(",")[0]) for line in lines[2:]]
    assert len(set(numbers[:-1])) == 1
    assert numbers[-1] == numbers[0] - 1


def test_exactly_sixteen_frames_omit_nothing():
    # This test's frame plus deep(14) down to deep(0).
    try:
        deep(14)
    except ValueError as error:
        caught = error
    lines = read_exception("stacktrace", caught)[0].splitlines()
    assert len(lines) == 1 + 16
    assert "omitted" not in "".join(lines)


def test_an_exception_never_raised_has_an_empty_stacktrace():
    assert read_exception("stacktrace", ValueError("x"))[0] == "Traceback (most recent call last):\n"


def test_a_stacktrace_over_the_limit_is_refused():
    try:
        raises_from_here()
    except ValueError as error:
        caught = error
    assert read_exception("stacktrace", caught, max_string_bytes=40)[1] == "limit_exceeded"


def test_a_stacktrace_with_a_surrogate_file_name_is_blocked():
    code = compile("raise ValueError", "bad\ud800name.py", "exec")
    try:
        types.FunctionType(code, {})()
    except ValueError as error:
        caught = error
    assert read_exception("stacktrace", caught) == BLOCKED


def test_a_stacktrace_with_a_str_subclass_file_name_is_blocked():
    code = compile("raise ValueError", "plain.py", "exec").replace(co_filename=StrSubclass("x.py"))
    try:
        types.FunctionType(code, {})()
    except ValueError as error:
        caught = error
    assert read_exception("stacktrace", caught) == BLOCKED


def test_a_very_long_reraised_chain_is_refused_rather_than_walked_without_end():
    try:
        raise ValueError
    except ValueError as error:
        caught = error
    for _ in range(5000):
        try:
            raise caught
        except ValueError:
            pass
    assert read_exception("stacktrace", caught)[1] == "limit_exceeded"


def test_reading_exceptions_changes_nothing_on_them():
    try:
        raises_from_here()
    except ValueError as error:
        caught = error
    before = (caught.args, caught.__traceback__, caught.__context__, caught.__cause__)
    for name in ("type", "message", "stacktrace"):
        read_exception(name, caught)
    assert (caught.args, caught.__traceback__, caught.__context__, caught.__cause__) == before


def test_a_type_name_is_judged_by_whichever_problem_the_read_reaches_first():
    def with_module(module):
        return type("Fine", (ValueError,), {"__module__": module})()

    assert read_exception("type", with_module("é" * 2049 + "\ud800"))[1] == "limit_exceeded"
    assert read_exception("type", with_module("\ud800" + "é" * 2049)) == BLOCKED
