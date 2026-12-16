"""The SIL compiler, for Struct's server.

``sil-core`` is the one compiler for SIL, so there is no Python version of it. Where the compiled
``_native`` module is absent, which is the normal state on the fallback wheel and in ordinary local
development, validation and compilation raise :class:`SilCompilerUnavailable`, and
:func:`compiler_status` reports it without raising. Ask it first to avoid the exception.

Unlike the rest of this package, this module raises on purpose: a refusal is the answer to the
question, and a validator that can't run must not look like one that passed. The SDK never imports
it, so customer processes don't load it. Importing it loads no native code.

Results are native objects. Import their types only for annotations, because they don't exist
without the compiled module::

    if TYPE_CHECKING:
        from struct_sdk_native._native import CompiledDefinition
"""

from __future__ import annotations

import inspect
from collections.abc import Callable
from dataclasses import dataclass
from importlib import import_module
from typing import TYPE_CHECKING, Any, Literal

if TYPE_CHECKING:
    from ._native import (
        CompiledDefinition,
        CompiledObservation,
        ConfigurationIndex,
        Diagnostic,
        PreparedDefinition,
    )

__all__ = [
    "DEFAULT_CHUNK_SIZE",
    "CompilerStatus",
    "CompilerUnavailableReason",
    "SilCompilerFault",
    "SilCompilerUnavailable",
    "SilRefused",
    "compile_definition",
    "compile_document",
    "compiler_status",
    "configuration_index",
    "prepare_definition",
    "validate_document",
]

# A compiled observation takes about 13 times its source text, so a chunk of the largest valid
# observations (four 32 KiB definitions each) holds about 100 MiB, and a typical one about 3 MiB.
DEFAULT_CHUNK_SIZE = 64

CompilerUnavailableReason = Literal[
    # Fallback wheel, or local development without a native build.
    "native_module_missing",
    # A native module is present but could not load.
    "native_module_failed",
]


class SilCompilerUnavailable(Exception):
    """This installation has no compiled ``sil-core``. Nothing was checked."""

    def __init__(self, reason: CompilerUnavailableReason) -> None:
        super().__init__(reason)
        self.reason: CompilerUnavailableReason = reason


class SilRefused(Exception):
    """The input isn't valid SIL. ``diagnostics`` holds every problem, from one stage."""

    def __init__(self, diagnostics: list[Diagnostic]) -> None:
        self.diagnostics: tuple[Diagnostic, ...] = tuple(diagnostics)
        super().__init__(f"{len(self.diagnostics)} problem(s): {self.diagnostics[:3]!r}")


class SilCompilerFault(Exception):
    """A bug in ``sil-core``, or no random bytes for a new ID. It says nothing about the input."""


@dataclass(frozen=True)
class CompilerStatus:
    """Whether this installation can compile SIL, and which versions it produces."""

    available: bool
    reason: CompilerUnavailableReason | None
    language_version: str | None
    normalization_version: str | None
    artifact_format: str | None


def _native() -> Any:
    try:
        native = import_module("struct_sdk_native._native")
    except ModuleNotFoundError as error:
        raise SilCompilerUnavailable("native_module_missing") from error
    except BaseException as error:
        # PyO3 raises a Rust panic as PanicException, which is not an Exception.
        if not isinstance(error, Exception) and type(error).__name__ != "PanicException":
            raise
        raise SilCompilerUnavailable("native_module_failed") from error
    return native


def compiler_status() -> CompilerStatus:
    """Report whether the compiler can run. Raises only what belongs to the host."""
    try:
        native = _native()
    except SilCompilerUnavailable as unavailable:
        return CompilerStatus(False, unavailable.reason, None, None, None)
    return CompilerStatus(
        available=True,
        reason=None,
        language_version=native.SIL_LANGUAGE_VERSION,
        normalization_version=native.SIL_NORMALIZATION_VERSION,
        artifact_format=native.SIL_ARTIFACT_FORMAT,
    )


def validate_document(document: bytes) -> int:
    """Run every stage on a whole document, and return how many observations it has.

    The GIL is released while this runs, which can be tens of seconds at the limits, so call it from
    a worker thread in async code.

    Raises:
        SilRefused: The document isn't valid.
        SilCompilerUnavailable: There is no compiled module.
        SilCompilerFault: The compiler itself failed.
    """
    count: int = _native().sil_validate_document(document)
    return count


def compile_document(
    document: bytes,
    # `object`, not `None`: the return value is checked at runtime.
    on_chunk: Callable[[list[CompiledObservation]], object],
    *,
    chunk_size: int = DEFAULT_CHUNK_SIZE,
) -> int:
    """Compile a whole document, handing ``on_chunk`` lists of up to ``chunk_size`` observations.

    Everything handed over is provisional until this returns, because a problem can come after any
    observation. Only commit what ``on_chunk`` saw afterwards. A document with fewer than
    ``chunk_size`` observations is handed over only once it has passed.

    ``on_chunk`` runs on this thread with the GIL held, and must return ``None``. Anything else
    raises ``TypeError``, because an ``async`` function or a generator would return without running
    its body, and nothing here can await a task or future it hands back. If it raises, it isn't called
    again, and its exception is raised once ``sil-core`` finishes the document. Raises what
    :func:`validate_document` raises, and returns how many observations the document has.
    """

    def call(chunk: list[CompiledObservation]) -> None:
        result: object = on_chunk(chunk)
        if result is not None:
            if inspect.iscoroutine(result):
                # Otherwise Python warns that it was never awaited.
                result.close()
            raise TypeError(
                f"on_chunk must return None, not {type(result).__name__}: "
                "use a plain function, not an async function or a generator"
            )

    count: int = _native().sil_compile_document(document, call, chunk_size)
    return count


def compile_definition(
    definition: bytes, *, runtime: Literal["python", "node", "ruby", "go", "rust"] = "python"
) -> CompiledDefinition:
    """Compile one definition for ``runtime``, given as JSON, without the checks across observations.

    The runtime is part of the definition's identity. A document carries its own runtime, so
    :func:`compile_document` needs none.
    Paths in problems are relative to the definition. Raises what :func:`validate_document` raises,
    and ``ValueError`` for an unknown runtime.
    """
    compiled: CompiledDefinition = _native().sil_compile_definition(definition, runtime)
    return compiled


def prepare_definition(artifact: bytes) -> PreparedDefinition:
    """Revalidate a stored artifact and retain only its combined-check signature, with no new IDs.

    Runs outside publication locks and releases the GIL. Raises what validate_document raises.
    """
    result: PreparedDefinition = _native().sil_prepare_definition(artifact)
    return result


def configuration_index() -> ConfigurationIndex:
    """An empty provisional index of enabled observations, for the locked publish check."""
    result: ConfigurationIndex = _native().ConfigurationIndex()
    return result
