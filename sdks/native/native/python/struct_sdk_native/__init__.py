"""Reports whether Struct's native capture runtime can run in this interpreter.

The same Python code ships in every wheel. Platform wheels add the compiled
``_native`` module; the ``py3-none-any`` fallback wheel does not, and that
absence is the normal state on unsupported interpreters and platforms,
including Python 3.15, free-threaded builds and Windows. This module runs inside customers' processes, so nothing here may
raise, log above DEBUG or load native code at import time.
"""

from __future__ import annotations

import logging
import platform
import sys
import sysconfig
from contextlib import suppress
from dataclasses import dataclass
from importlib import import_module, metadata
from typing import Literal

__all__ = ["CapabilityReport", "UnavailableReason", "capability_report"]

logger = logging.getLogger(__name__)
logger.addHandler(logging.NullHandler())

UnavailableReason = Literal[
    # Fallback wheel: this platform has no native build.
    "native_module_missing",
    # A native module is present but could not load, for example a damaged file.
    "native_module_failed",
    "unsupported_platform",
    "adapter_unavailable",
]


@dataclass(frozen=True)
class CapabilityReport:
    """What this installation can do. ``reason`` is set when not ``available``."""

    available: bool
    reason: UnavailableReason | None
    native_loaded: bool
    package_version: str | None
    native_version: str | None
    index_step: bool = False


def _package_version() -> str | None:
    try:
        return metadata.version("struct-sdk-native")
    except Exception:
        # A host's logging handler can raise; that must not escape either.
        with suppress(Exception):
            logger.debug("Could not read the struct-sdk-native version", exc_info=True)
        return None


def capability_report() -> CapabilityReport:
    """Report capture availability. Raises only what belongs to the host, like KeyboardInterrupt."""
    reason: UnavailableReason | None
    native_version = None
    index_step = False
    try:
        supported = (
            sys.implementation.name == "cpython"
            and sys.version_info[:2] in ((3, 12), (3, 13), (3, 14))
            # 3.14.0 misses a generator-close event and 3.14.0 to 3.14.4 run the incremental
            # garbage collector that 3.14.5 reverted, so capture starts at 3.14.5.
            and (sys.version_info[:2] != (3, 14) or sys.version_info[:3] >= (3, 14, 5))
            # Capture relies on the interpreter lock, so free-threaded builds are unsupported.
            and not sysconfig.get_config_var("Py_GIL_DISABLED")
            and (
                (sys.platform == "darwin" and platform.machine() in {"arm64", "x86_64"})
                # glibc and musl both have compiled wheels. Wheel tags, not this probe,
                # keep an older glibc on the fallback wheel, which reports the module missing.
                or (sys.platform == "linux" and platform.machine() in {"x86_64", "aarch64"})
            )
        )
    except Exception:
        # An unavailable platform probe cannot establish capture eligibility.
        # Host interrupts remain outside ordinary failure containment.
        with suppress(Exception):
            logger.debug("Could not probe native capture platform", exc_info=True)
        supported = False
    if not supported:
        return CapabilityReport(
            False, "unsupported_platform", False, _package_version(), None
        )
    try:
        native = import_module("struct_sdk_native._native")
        native_version = native.native_version()
        reason = None if native.adapter_layout_verified() else "adapter_unavailable"
        index_step = reason is None and getattr(native, "SIL_INDEX_STEP", False)
    except ModuleNotFoundError:
        reason = "native_module_missing"
    except BaseException as error:
        # PyO3 raises a Rust panic as PanicException, which is not an Exception.
        if (
            not isinstance(error, Exception)
            and type(error).__name__ != "PanicException"
        ):
            raise
        with suppress(Exception):
            logger.debug(
                "The struct-sdk-native native module failed to load", exc_info=True
            )
        reason = "native_module_failed"
    return CapabilityReport(
        available=reason is None,
        reason=reason,
        native_loaded=native_version is not None,
        package_version=_package_version(),
        native_version=native_version,
        index_step=index_step,
    )
