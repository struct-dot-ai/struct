"""Zero-code activation through OpenTelemetry's auto-instrumentation CLI.

    OTEL_PYTHON_DISTRO=struct STRUCT_INGEST_KEY=pk-... opentelemetry-instrument python app.py

runs ``struct.init()`` in full-app mode before the app starts. Service identity
comes from the standard ``OTEL_SERVICE_NAME`` / ``OTEL_RESOURCE_ATTRIBUTES``
variables and the endpoint from ``STRUCT_INGEST_URL``.
"""

from __future__ import annotations

import logging
import os
from importlib.metadata import EntryPoint
from typing import Any, Optional

# distro.py is marked with a file-wide typing suppression upstream, so mypy sees no attributes.
from opentelemetry.instrumentation.distro import (
    BaseDistro,  # type: ignore[attr-defined]
)

from struct_sdk.core import DEFAULT_ENDPOINT, _contain_host_handlers

logger = logging.getLogger(__name__)
_contain_host_handlers(logger)

_STRUCT = "struct"
_LOADER_LOGGER = "opentelemetry.instrumentation.auto_instrumentation._load"
_SKIPPED_CONFIGURATOR_NOTE = "Configuration of %s not loaded because %s is set by %s"


class _SkippedConfiguratorNote(logging.Filter):
    """Drops the loader's WARNING for each configurator Struct's distro skipped."""

    def filter(self, record: logging.LogRecord) -> bool:
        args = record.args if isinstance(record.args, tuple) else ()
        return not (record.msg == _SKIPPED_CONFIGURATOR_NOTE and len(args) > 1 and args[1] == _STRUCT)


class StructDistro(BaseDistro):
    def _configure(self, **kwargs: Any) -> None:
        ingest_key = os.environ.get("STRUCT_INGEST_KEY")
        if not ingest_key:
            logger.warning("OTEL_PYTHON_DISTRO=struct but STRUCT_INGEST_KEY is not set; Struct is off")
            return
        # The configurator phase runs after this and every configurator (such as
        # opentelemetry-distro's) installs its own global providers, which
        # OpenTelemetry refuses with three WARNINGs. Struct registers none, so
        # naming it selects no configurator, unless the user chose one.
        if "OTEL_PYTHON_CONFIGURATOR" not in os.environ:
            os.environ["OTEL_PYTHON_CONFIGURATOR"] = _STRUCT
            logging.getLogger(_LOADER_LOGGER).addFilter(_SkippedConfiguratorNote())
        from struct_sdk import struct

        struct.init(ingest_key, endpoint=os.environ.get("STRUCT_INGEST_URL") or DEFAULT_ENDPOINT)

    def load_instrumentor(self, entry_point: EntryPoint, **kwargs: Any) -> None:
        # struct.init() already instrumented the libraries Struct supports.
        pass


def distro() -> Optional[StructDistro]:
    # The loader takes the first distro it finds when OTEL_PYTHON_DISTRO is
    # unset and skips entry points that return a non-distro, so returning None
    # keeps an installed Struct SDK from replacing the host's distro.
    if os.environ.get("OTEL_PYTHON_DISTRO") == _STRUCT:
        return StructDistro()
    return None
