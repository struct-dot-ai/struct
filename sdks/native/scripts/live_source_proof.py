"""Run an installed release wheel's source proof on CPython 3.14.5+ against warning-prone files.

Install the native wheel and opentelemetry-api==1.45.1 in an isolated CPython 3.14.5 or later
environment, then run this file with --revision <source SHA> from outside the source tree. Each
case writes a synthetic module whose target function is clean, adds warning-prone 3.14 source
outside that target (before or after import), and installs an except point on the target
through Discovery and Lifecycle. No services, exports or customer data are used.
"""

import argparse
import hashlib
import importlib
import importlib.metadata
import json
import platform
import sys
import tempfile
import warnings
from collections.abc import Callable
from pathlib import Path
from typing import Any

from struct_sdk_native import _native, plans, sil
from struct_sdk_native._native import Discovery
from struct_sdk_native.lifecycle import Lifecycle, Observation

TARGET = (
    "def target(error):\n"
    "    try:\n"
    "        raise error\n"
    "    except ValueError as caught:\n"
    "        return caught\n"
)
FINALLY = "    try:\n        pass\n    finally:\n"
LOOP_FINALLY = "    for _ in []:\n        try:\n            pass\n        finally:\n"
# Each is valid 3.14 source that CPython warns about while compiling it.
REFUSED = {
    "template string with an invalid escape": 'text = t"\\d{1}"\n',
    "template string called": 'def call():\n    return t"{1}"()\n',
    "template string subscripted": 'def item():\n    return t"{1}"[0]\n',
    "return in finally": "def exits():\n" + FINALLY + "        return 1\n",
    "break in finally": "def exits():\n" + LOOP_FINALLY + "            break\n",
    "continue in finally": "def exits():\n" + LOOP_FINALLY + "            continue\n",
}
# The compiler warns before rejecting it, so only a file changed after import has it.
CHANGED_ONLY = {
    "class-body return under finally": "try:\n    pass\nfinally:\n    class Late:\n        return 1\n"
}
# Exits that stay inside the finally, and a clean template string: these still install.
CONTROL = (
    "def other():\n"
    + FINALLY
    + "        def inner():\n            return 1\n"
    + "        for item in []:\n            if item:\n                break\n            continue\n"
    + "        while False:\n            break\n"
    + "    return 2\n"
    + 'text = t"{1}\\t"\n'
)
HOST_WARNING = ("UserWarning", "host warning after the attempt")


def definition(module: str) -> dict[str, Any]:
    return {
        "target": {"module": module, "symbol": "target"},
        "at": {"event": "except", "handler": {"source": "ValueError"}},
        "capture": {"kind": {"read": "exception.type", "type": "string"}},
        "emit": {
            "event": {"name": "proof.except", "attributes": {"kind": {"field": "kind"}}}
        },
    }


def attempt(
    module: str, generation: int, consume: Callable[[Any], None]
) -> tuple[Lifecycle | None, str, bool, str | None, list[str]]:
    """Discovery proves the source first; Lifecycle proves it again when it installs."""
    source = definition(module)
    selected = Discovery().run([("except", True, [source])])[0]
    if selected.outcome != "selected":
        (candidate,) = selected.candidates
        return (
            None,
            f"{selected.outcome}: {candidate.code}",
            False,
            candidate.detail,
            [],
        )
    lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    assert lowered.reason is None, lowered.reason
    runtime = Lifecycle(consume)
    item = Observation(
        "except",
        "inc",
        0,
        "except",
        "except",
        lowered.plan,
        selected.target.code_generation,
    )
    prepared = runtime.prepare(
        [item], generation=generation, publication_revision=generation
    )
    installed = prepared is not None and runtime.activate(prepared)
    refused = [str(target[-1]) for target in runtime.refused_targets]
    return runtime, "selected", installed, runtime.reason, refused


def run_case(
    directory: str, index: int, name: str, suffix: str, when: str
) -> dict[str, Any]:
    module = f"_proof_host_{index}"
    path = Path(directory, module + ".py")
    clean = TARGET + "\n"
    path.write_text(clean + (suffix if when == "before import" else ""))
    with warnings.catch_warnings(record=True) as at_import:
        warnings.simplefilter("always")
        importlib.invalidate_caches()
        host = importlib.import_module(module)
    if when == "after import":
        path.write_text(clean + suffix)
    original = host.target.__code__
    records = []
    shown = []
    handler = warnings.showwarning

    def showwarning(
        message: Any, category: type[Warning], *args: Any, **kwargs: Any
    ) -> None:
        shown.append((category.__name__, str(message)))

    with warnings.catch_warnings():
        warnings.simplefilter("always")
        warnings.showwarning = showwarning
        filters = list(warnings.filters)
        runtime, discovery, installed, reason, refused = attempt(
            module, index + 1, records.append
        )
        unchanged_filters = warnings.filters == filters
        unchanged_handler = warnings.showwarning is showwarning
        during = list(shown)
        error = ValueError("host")
        result = host.target(error)
        warnings.warn(HOST_WARNING[1], UserWarning)
        after = shown[len(during) :]
    assert warnings.showwarning is handler
    outcome = {
        "case": name,
        "suffix_added": when,
        "import_warnings": [w.category.__name__ for w in at_import],
        "discovery": discovery,
        "installed": installed,
        "reason": reason,
        "refused_targets": refused,
        "code_unchanged": host.target.__code__ is original,
        "host_result_ok": result is error,
        "captures": len(records),
        "warnings_during_attempt": during,
        "filters_unchanged": unchanged_filters,
        "handler_unchanged": unchanged_handler,
        "host_warning_after": after,
    }
    assert runtime is None or runtime.close()
    del sys.modules[module]
    return outcome


def passed(case: dict[str, Any]) -> bool:
    if case["case"].startswith("control"):
        expected = case["installed"] and case["captures"] == 1
    else:
        expected = (
            not case["installed"]
            and "source_unverifiable" in [*case["refused_targets"], case["reason"]]
            and case["code_unchanged"]
            and case["captures"] == 0
        )
    return (
        expected
        and case["host_result_ok"]
        and not case["warnings_during_attempt"]
        and case["filters_unchanged"]
        and case["handler_unchanged"]
        and case["host_warning_after"] == [HOST_WARNING]
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    assert sys.version_info >= (3, 14, 5) and sys.version_info[:2] == (3, 14), (
        sys.version
    )
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), (
        "release wheel required"
    )
    cases = []
    with tempfile.TemporaryDirectory(prefix="struct-proof-host-") as directory:
        sys.path.insert(0, directory)
        try:
            index = 0
            for name, suffix in REFUSED.items():
                for when in ("before import", "after import"):
                    cases.append(run_case(directory, index, name, suffix, when))
                    index += 1
            for name, suffix in CHANGED_ONLY.items():
                cases.append(run_case(directory, index, name, suffix, "after import"))
                index += 1
            control = "control: exits inside finally, clean template string"
            cases.append(run_case(directory, index, control, CONTROL, "before import"))
        finally:
            sys.path.remove(directory)
    failures = [
        f"{case['case']} / {case['suffix_added']}" for case in cases if not passed(case)
    ]
    binary = Path(_native.__file__)
    print(
        json.dumps(
            {
                "revision": args.revision,
                "python": sys.version,
                "platform": platform.platform(),
                "native_version": importlib.metadata.version("struct-sdk-native"),
                "extension_path": str(binary),
                "extension_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "cases": cases,
                "failures": failures,
            },
            indent=2,
        )
    )
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
