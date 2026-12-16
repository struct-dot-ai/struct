"""What the SIL compiler does where the compiled module is absent or broken. These always run."""

import subprocess
import sys
from types import SimpleNamespace

import pytest
from struct_sdk_native import sil


def _import_raising(error: BaseException):
    def fake_import(name: str):
        raise error

    return fake_import


CALLS = [
    lambda: sil.validate_document(b"{}"),
    lambda: sil.compile_document(b"{}", lambda chunk: None),
    lambda: sil.compile_definition(b"{}"),
]


@pytest.mark.parametrize("call", CALLS)
def test_without_a_compiled_module_nothing_can_look_like_it_passed(monkeypatch, call):
    monkeypatch.setattr(
        sil, "import_module", _import_raising(ModuleNotFoundError("struct_sdk_native._native"))
    )

    with pytest.raises(sil.SilCompilerUnavailable) as raised:
        call()

    assert raised.value.reason == "native_module_missing"


def test_the_status_reports_a_missing_module_without_raising(monkeypatch):
    monkeypatch.setattr(sil, "import_module", _import_raising(ModuleNotFoundError("nope")))

    status = sil.compiler_status()

    assert status == sil.CompilerStatus(False, "native_module_missing", None, None, None)


@pytest.mark.parametrize("call", CALLS)
def test_a_module_that_cannot_load_is_reported_as_failed(monkeypatch, call):
    monkeypatch.setattr(sil, "import_module", _import_raising(ImportError("bad ELF header")))

    with pytest.raises(sil.SilCompilerUnavailable) as raised:
        call()

    assert raised.value.reason == "native_module_failed"
    assert sil.compiler_status().reason == "native_module_failed"


def test_a_rust_panic_while_loading_is_reported_as_failed(monkeypatch):
    # PyO3's real PanicException derives from BaseException, as this stand-in does.
    class PanicException(BaseException):
        pass

    monkeypatch.setattr(sil, "import_module", _import_raising(PanicException("boom")))

    assert sil.compiler_status().reason == "native_module_failed"


@pytest.mark.parametrize("signal", [KeyboardInterrupt, SystemExit])
def test_the_hosts_own_signals_are_not_swallowed(monkeypatch, signal):
    monkeypatch.setattr(sil, "import_module", _import_raising(signal()))

    with pytest.raises(signal):
        sil.compiler_status()


def test_importing_the_module_loads_no_native_code_and_prints_nothing():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, struct_sdk_native.sil; assert 'struct_sdk_native._native' not in sys.modules",
        ],
        capture_output=True,
        text=True,
        check=True,
    )

    assert result.stdout == ""
    assert result.stderr == ""


def test_importing_the_package_does_not_import_the_compiler():
    subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, struct_sdk_native; assert 'struct_sdk_native.sil' not in sys.modules",
        ],
        check=True,
    )


def test_a_refusal_keeps_every_diagnostic_and_names_the_first_few():
    diagnostics = [SimpleNamespace(code=f"code_{index}") for index in range(5)]

    refusal = sil.SilRefused(diagnostics)

    assert refusal.diagnostics == tuple(diagnostics)
    assert "5 problem(s)" in str(refusal)
    assert "code_2" in str(refusal)
    assert "code_3" not in str(refusal)
