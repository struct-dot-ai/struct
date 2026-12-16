"""The capability report a customer process can always ask for."""

import dataclasses
import logging
import subprocess
import sys
from types import SimpleNamespace

import pytest
import struct_sdk_native
from struct_sdk_native import capability_report


@pytest.fixture(autouse=True)
def supported_interpreter(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native,
        "sys",
        SimpleNamespace(
            implementation=SimpleNamespace(name="cpython"),
            version_info=(3, 12),
            platform="darwin",
        ),
    )
    monkeypatch.setattr(struct_sdk_native.platform, "machine", lambda: "arm64")
    monkeypatch.setattr(struct_sdk_native.sysconfig, "get_config_var", lambda name: None)


def _import_raising(error: Exception):
    def fake_import(name: str):
        raise error

    return fake_import


def test_a_platform_without_a_native_build_reports_unavailable(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        _import_raising(
            ModuleNotFoundError("No module named 'struct_sdk_native._native'")
        ),
    )

    report = capability_report()

    assert report.available is False
    assert report.reason == "native_module_missing"
    assert report.native_loaded is False
    assert report.native_version is None


def test_a_free_threaded_build_is_an_unsupported_platform(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native.sysconfig,
        "get_config_var",
        lambda name: 1 if name == "Py_GIL_DISABLED" else None,
    )
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda name: pytest.fail("loaded the native module on a free-threaded build"),
    )

    report = capability_report()

    assert report.available is False
    assert report.reason == "unsupported_platform"
    assert report.native_loaded is False


def test_a_native_module_that_cannot_load_reports_unavailable_without_raising(
    monkeypatch,
):
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        _import_raising(ImportError("bad ELF header")),
    )

    report = capability_report()

    assert report.available is False
    assert report.reason == "native_module_failed"
    assert report.native_loaded is False


def test_a_native_module_that_breaks_when_called_reports_unavailable_without_raising(
    monkeypatch,
):
    def native_version() -> str:
        raise RuntimeError("broken build")

    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda name: SimpleNamespace(native_version=native_version),
    )

    report = capability_report()

    assert report.reason == "native_module_failed"
    assert report.native_loaded is False


def test_a_rust_panic_reports_unavailable_without_raising(monkeypatch):
    # PyO3's real PanicException derives from BaseException, as this stand-in does.
    class PanicException(BaseException):
        pass

    def native_version() -> str:
        raise PanicException("boom")

    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda name: SimpleNamespace(native_version=native_version),
    )

    report = capability_report()

    assert report.reason == "native_module_failed"
    assert report.native_loaded is False


@pytest.mark.parametrize("signal", [KeyboardInterrupt, SystemExit])
def test_the_hosts_own_signals_are_not_swallowed(monkeypatch, signal):
    monkeypatch.setattr(struct_sdk_native, "import_module", _import_raising(signal()))

    with pytest.raises(signal):
        capability_report()


def test_a_verified_native_module_reports_capture_available(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda name: SimpleNamespace(
            native_version=lambda: "9.9.9",
            adapter_layout_verified=lambda: True,
        ),
    )

    report = capability_report()

    assert report.available is True
    assert report.reason is None
    assert report.native_loaded is True
    assert report.native_version == "9.9.9"


@pytest.mark.parametrize(
    "system,machine",
    [
        ("darwin", "arm64"),
        ("darwin", "x86_64"),
        # glibc and musl alike: the wheel tag chose the module, so libc is not probed.
        ("linux", "x86_64"),
        ("linux", "aarch64"),
    ],
)
@pytest.mark.parametrize("version", [(3, 12, 0), (3, 13, 0), (3, 14, 5), (3, 14, 10)])
def test_every_platform_with_a_compiled_wheel_loads_native(
    monkeypatch, system, machine, version
):
    monkeypatch.setattr(struct_sdk_native.sys, "version_info", version)
    monkeypatch.setattr(struct_sdk_native.sys, "platform", system)
    monkeypatch.setattr(struct_sdk_native.platform, "machine", lambda: machine)
    monkeypatch.setattr(
        struct_sdk_native.platform, "libc_ver", lambda: pytest.fail("libc probed")
    )
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda _: SimpleNamespace(
            native_version=lambda: "9.9.9",
            adapter_layout_verified=lambda: True,
        ),
    )

    report = capability_report()

    assert report.available is True
    assert report.native_loaded is True


@pytest.mark.parametrize(
    "implementation,version,system,machine",
    [
        ("pypy", (3, 12), "darwin", "arm64"),
        ("cpython", (3, 15), "darwin", "arm64"),
        ("cpython", (3, 11), "linux", "x86_64"),
        ("cpython", (3, 12), "linux", "riscv64"),
        ("cpython", (3, 12), "win32", "AMD64"),
        # Before 3.14.5: a missed generator-close event, then the reverted incremental GC.
        ("cpython", (3, 14, 0), "linux", "x86_64"),
        ("cpython", (3, 14, 4), "darwin", "arm64"),
    ],
)
def test_unsupported_platform_never_loads_native(
    monkeypatch, implementation, version, system, machine
):
    monkeypatch.setattr(
        struct_sdk_native,
        "sys",
        SimpleNamespace(
            implementation=SimpleNamespace(name=implementation),
            version_info=version,
            platform=system,
        ),
    )
    monkeypatch.setattr(struct_sdk_native.platform, "machine", lambda: machine)
    monkeypatch.setattr(
        struct_sdk_native, "import_module", lambda _: pytest.fail("native loaded")
    )
    assert capability_report().reason == "unsupported_platform"



def test_free_threaded_build_is_unsupported_without_loading_native(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native,
        "sys",
        SimpleNamespace(
            implementation=SimpleNamespace(name="cpython"),
            version_info=(3, 14, 9),
            platform="linux",
        ),
    )
    monkeypatch.setattr(struct_sdk_native.platform, "machine", lambda: "x86_64")
    monkeypatch.setattr(
        struct_sdk_native.sysconfig,
        "get_config_var",
        lambda name: 1 if name == "Py_GIL_DISABLED" else None,
    )
    monkeypatch.setattr(
        struct_sdk_native, "import_module", lambda _: pytest.fail("native loaded")
    )
    report = capability_report()
    assert not report.available and not report.native_loaded
    assert report.reason == "unsupported_platform"


def test_unverified_adapter_remains_unavailable(monkeypatch):
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        lambda _: SimpleNamespace(
            native_version=lambda: "9.9.9", adapter_layout_verified=lambda: False
        ),
    )
    assert capability_report().reason == "adapter_unavailable"


def test_a_missing_distribution_record_does_not_break_the_report(monkeypatch):
    def version(name: str) -> str:
        raise struct_sdk_native.metadata.PackageNotFoundError(name)

    monkeypatch.setattr(struct_sdk_native.metadata, "version", version)

    assert capability_report().package_version is None


def test_a_host_logging_handler_that_raises_cannot_break_the_report(monkeypatch):
    class RaisingHandler(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            raise RuntimeError("host handler is broken")

    def version(name: str) -> str:
        raise struct_sdk_native.metadata.PackageNotFoundError(name)

    logger = logging.getLogger("struct_sdk_native")
    handler = RaisingHandler()
    logger.addHandler(handler)
    previous_level = logger.level
    logger.setLevel(logging.DEBUG)
    monkeypatch.setattr(struct_sdk_native.metadata, "version", version)
    monkeypatch.setattr(
        struct_sdk_native,
        "import_module",
        _import_raising(ImportError("bad ELF header")),
    )
    try:
        report = capability_report()
    finally:
        logger.setLevel(previous_level)
        logger.removeHandler(handler)

    assert report.reason == "native_module_failed"
    assert report.package_version is None


def test_the_report_cannot_be_changed_by_a_caller():
    with pytest.raises(dataclasses.FrozenInstanceError):
        capability_report().available = True


def test_importing_the_package_loads_no_native_code_and_prints_nothing():
    # These tests run on the pure project, which has no compiled module to load.
    # check-installed in build_struct-sdk-native.yml makes the same check on the real wheels.
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            (
                "import sys, struct_sdk_native; "
                "assert 'struct_sdk_native._native' not in sys.modules"
            ),
        ],
        capture_output=True,
        text=True,
        check=True,
    )

    assert result.stdout == ""
    assert result.stderr == ""


def test_platform_probe_failure_is_unavailable_without_loading_native(monkeypatch):
    def denied():
        raise OSError("host denied platform probe")

    monkeypatch.setattr(struct_sdk_native.platform, "machine", denied)
    monkeypatch.setattr(
        struct_sdk_native, "import_module", lambda _: pytest.fail("native loaded")
    )
    report = capability_report()
    assert not report.available and not report.native_loaded
    assert report.reason == "unsupported_platform"


def test_platform_probe_preserves_host_interrupt(monkeypatch):
    def interrupted():
        raise KeyboardInterrupt

    monkeypatch.setattr(struct_sdk_native.platform, "machine", interrupted)
    with pytest.raises(KeyboardInterrupt):
        capability_report()
