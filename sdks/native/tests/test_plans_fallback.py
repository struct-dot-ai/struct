"""The internal plan surface stays inert and fail-open without native code."""

import subprocess
import sys

import pytest
from struct_sdk_native import plans


@pytest.mark.parametrize(
    "error,reason",
    [
        (ModuleNotFoundError(), "unsupported_capability"),
        (KeyboardInterrupt(), "plan_failed"),
    ],
)
def test_lowering_failure_is_silent(monkeypatch, capsys, error, reason):
    def fail(name):
        raise error

    monkeypatch.setattr(plans, "import_module", fail)
    assert plans.lower(None) == plans.PlanResult(None, reason)
    assert capsys.readouterr() == ("", "")


def test_imports_neither_extension_nor_server_compiler():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, struct_sdk_native.plans; assert 'struct_sdk_native._native' not in sys.modules; assert 'struct_sdk_native.sil' not in sys.modules",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert (result.stdout, result.stderr) == ("", "")


def test_fault_reporting_does_not_inspect_host_exception_objects(monkeypatch):
    class Hostile(ValueError):
        def __getattribute__(self, name):
            raise AssertionError("must not inspect a host exception")

    def fail(name):
        raise Hostile()

    monkeypatch.setattr(plans, "import_module", fail)
    assert plans.lower(None) == plans.PlanResult(None, "plan_failed")
