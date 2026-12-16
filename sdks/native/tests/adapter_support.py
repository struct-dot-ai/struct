"""Shared helpers for the tests that drive the real adapter against real CPython objects.

They need the compiled module built with the `adapter-test-surface` feature. Without it they skip,
because ordinary development has no Rust, unless STRUCT_SDK_NATIVE_REQUIRE_ADAPTER=1 says the
module must be there, as CI does.
"""

import importlib
import os
import sys

import pytest


def _load_native():
    try:
        native = importlib.import_module("struct_sdk_native._native")
    except ModuleNotFoundError:
        native = None
    if native is not None and hasattr(native, "_adapter_read"):
        return native
    message = "needs the compiled module built with the adapter-test-surface feature"
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
        pytest.fail(message, pytrace=False)
    pytest.skip(message, allow_module_level=True)


native = _load_native()


class RanCustomerCode(AssertionError):
    pass


CALLS: list[str] = []
ARMED = [False]
AUDITING: list[bool] = [False]
AUDIT_EVENTS: list[str] = []


def _record_audit_event(event, args):
    if AUDITING[0]:
        AUDIT_EVENTS.append(event)


# A hook can't be removed, so it stays for the whole test process and only records in a block.
sys.addaudithook(_record_audit_event)


def called(name: str) -> None:
    """A hostile method records its call and raises, if the test has armed the trap."""
    if ARMED[0]:
        CALLS.append(name)
        raise RanCustomerCode(name)


class HostileMethods:
    """Every method a careless reader could reach. Built so that setup can still use them."""

    def __eq__(self, other):
        called("__eq__")
        return self is other

    def __ne__(self, other):
        called("__ne__")
        return self is not other

    def __hash__(self):
        called("__hash__")
        return object.__hash__(self)

    def __repr__(self):
        called("__repr__")
        return "hostile"

    def __str__(self):
        called("__str__")
        return "hostile"

    def __format__(self, spec):
        called("__format__")
        return "hostile"

    def __bool__(self):
        called("__bool__")
        return True

    def __len__(self):
        called("__len__")
        return 0

    def __iter__(self):
        called("__iter__")
        return iter(())

    def __contains__(self, item):
        called("__contains__")
        return False

    def __getitem__(self, key):
        called("__getitem__")
        return 0

    def __index__(self):
        called("__index__")
        return 0

    def __int__(self):
        called("__int__")
        return 0

    def __float__(self):
        called("__float__")
        return 0.0


class no_customer_code:
    """Arms the hostile methods and turns a profiler on for a block that holds one or more reads.
    Any Python function entered during the block fails the test, so this catches customer code the
    hostile classes didn't think to record. The profiler can't see inside an audit hook, so a hook
    records those events too. Reads of locals go directly inside the block, because the adapter
    reads the frame that calls it."""

    def __enter__(self):
        self.entered: list[str] = []
        exit_code = type(self).__exit__.__code__

        def profile(frame, event, arg):
            # Reading `f_code` is itself audited, and that isn't the read's doing.
            auditing = AUDITING[0]
            AUDITING[0] = False
            if event == "call" and frame.f_code is not exit_code:
                self.entered.append(frame.f_code.co_qualname)
            AUDITING[0] = auditing

        del CALLS[:]
        self.exception_before = sys.exception()
        ARMED[0] = True
        del AUDIT_EVENTS[:]
        sys.setprofile(profile)
        AUDITING[0] = True
        return self

    def __exit__(self, kind, value, traceback):
        AUDITING[0] = False
        sys.setprofile(None)
        ARMED[0] = False
        if kind is None:
            assert CALLS == [], f"hostile methods ran: {CALLS}"
            assert self.entered == [], f"Python functions ran during the read: {self.entered}"
            assert AUDIT_EVENTS == [], f"audit events fired during the read: {AUDIT_EVENTS}"
            assert sys.exception() is self.exception_before
        return False


def read(obj, *path, declared="int", **options):
    """Reads a path from a value handed over as the observation's return value."""
    arguments = list(path)
    settings = {"result": obj, **options}
    with no_customer_code():
        return native._adapter_read("result", arguments, declared, settings)


def key(name):
    return ("key", name)


def field(name):
    return ("field", name)


VALID_INT_5 = (5, "valid", "present", 0)
MISSING = (None, "missing", "absent", 0)
BLOCKED = (None, "blocked_read", "unknown", 0)
LIMIT = (None, "limit_exceeded", "unknown", 0)
MISMATCH_PRESENT = (None, "type_mismatch", "present", 0)
MISMATCH_ABSENT = (None, "type_mismatch", "absent", 0)
NULL = (None, "null", "present", 0)
