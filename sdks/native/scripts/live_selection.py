"""Live check of structural selection in a real CPython 3.12 process.

Needs the compiled module (`maturin develop --release`). From this package's folder:

    .venv/bin/python -I scripts/live_selection.py ../../contracts/sil <an empty scratch folder>

Loads a small `acme` application plus every standard-library module that imports cleanly, compiles
the valid SIL examples and the selection fixtures with the real compiler, and binds them with the real
discovery pass. Then it times passes over a few thousand targets in real standard-library code.
"""

import importlib
import inspect
import json
import platform
import sys
import textwrap
import time
import types
from pathlib import Path
from typing import Any, NamedTuple

from struct_sdk_native import _native, sil
from struct_sdk_native._native import Discovery

# What one native discovery look visits at most (`discovery_state.rs:DEFAULT_BUDGET`).
DEFAULT_DISCOVERY_BUDGET = 100_000


class OfferedObservation(NamedTuple):
    """`(id, enabled, versions)`, as native discovery takes an offered Observation."""

    id: str
    enabled: bool
    versions: list[Any]

CONTRACTS, SCRATCH = Path(sys.argv[1]), Path(sys.argv[2])

ACME = {
    "__init__.py": "",
    # The old release: `count(self, limit)`, so versions that read `max_items` don't bind.
    "query.py": """
        class QueryService:
            def count(self, limit, fallback=0, request=None):
                total = limit
                return {"total": total, "count": total}
        """,
    "jobs.py": """
        def run(job, parent=None):
            return job
        """,
    "checkout.py": """
        def checkout(cart):
            return cart
        """,
    "users.py": """
        class DuplicateException(Exception):
            pass

        def store(user):
            try:
                return user
            except DuplicateException:
                return None
        """,
    # `change` is an alias of another declaration, so it can't be pinned down.
    "queue.py": """
        def _change_impl(delta):
            return {"size": delta, "delta": delta}

        change = _change_impl
        """,
}

SKIPPED: dict[str, str] = {}
SKIP = {"antigravity", "this", "idlelib", "tkinter", "turtle", "turtledemo", "pydoc", "__main__"}


def load_application() -> None:
    root = SCRATCH / "app"
    (root / "acme").mkdir(parents=True, exist_ok=True)
    for name, source in ACME.items():
        (root / "acme" / name).write_text(textwrap.dedent(source))
    sys.path.insert(0, str(root))
    for name in ("acme.query", "acme.jobs", "acme.checkout", "acme.users", "acme.queue"):
        importlib.import_module(name)
    for name in sorted(sys.stdlib_module_names - SKIP):
        try:
            importlib.import_module(name)
        except (ImportError, OSError, RuntimeError, AttributeError, SystemExit) as error:
            # Some need a GUI, another platform or a missing system library.
            SKIPPED[name] = type(error).__name__


def normalized(definition: dict) -> dict:
    return json.loads(sil.compile_definition(json.dumps(definition).encode()).normalized_json)["definition"]


def fixture_observations() -> list[OfferedObservation]:
    offered = []
    for path in sorted((CONTRACTS / "examples/valid").glob("*.json")):
        def keep(chunk, path=path):
            for observation in chunk:
                versions = [json.loads(v.definition.normalized_json)["definition"] for v in observation.versions]
                offered.append(OfferedObservation(f"{path.stem}/{observation.id}", observation.enabled, versions))

        sil.compile_document(path.read_bytes(), keep)
    for case in json.loads((CONTRACTS / "selection/cases.json").read_text()):
        offered.append(
            OfferedObservation(
                f"selection/{case['name']}", case["enabled"], [normalized(c) for c in case["candidates"]]
            )
        )
    # Built from the fixture's own shape: an alias target, and a module this process never imported.
    base = json.loads((CONTRACTS / "selection/cases.json").read_text())[0]["candidates"][1]
    alias = dict(base, target={"module": "acme.queue", "symbol": "change"})
    alias["capture"] = {"limit": {"read": "args['delta']", "type": "int"}}
    offered.append(OfferedObservation("live/alias", True, [normalized(alias)]))
    absent = dict(base, target={"module": "acme.reports", "symbol": "summary"})
    offered.append(OfferedObservation("live/not-imported", True, [normalized(absent)]))
    return offered


def stdlib_observations(limit: int) -> list[OfferedObservation]:
    """One observation per plain function found in loaded standard-library modules, reading its first
    parameter. The harness may call Python freely here; only the pass is under test."""
    template = json.loads((CONTRACTS / "selection/cases.json").read_text())[0]["candidates"][1]
    offered = []
    for name, module in sorted(sys.modules.items()):
        if not isinstance(module, types.ModuleType) or name.startswith("acme") or "struct" in name:
            continue
        for attribute, value in sorted(vars(module).items()):
            code = getattr(value, "__code__", None)
            if not inspect.isfunction(value) or code is None or value.__module__ != name:
                continue
            if code.co_qualname != attribute or code.co_argcount == 0:
                continue
            definition = dict(template, target={"module": name, "symbol": attribute})
            definition["capture"] = {"limit": {"read": f"args['{code.co_varnames[0]}']", "type": "int"}}
            offered.append(OfferedObservation(f"stdlib/{name}:{attribute}", True, [definition]))
            if len(offered) >= limit:
                return offered
    return offered


def main() -> None:
    load_application()
    fixtures = fixture_observations()
    summary = {
        "python": sys.version,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "modules_loaded": len(sys.modules),
        "stdlib_modules_skipped": SKIPPED,
        "layout_verified": _native.adapter_layout_verified(),
    }

    reports = Discovery().run(fixtures)
    rows = []
    for observation, report in zip(fixtures, reports):
        rows.append(
            {
                "observation": observation.id,
                "outcome": report.outcome,
                "selected": report.selected_index,
                "code": report.code,
                "versions": [[c.state, c.code, c.detail] for c in report.candidates],
            }
        )
    summary["fixtures"] = rows

    stdlib = stdlib_observations(3000)
    # Normalize through the real compiler, like the fixtures.
    stdlib = [OfferedObservation(o.id, True, [normalized(v) for v in o.versions]) for o in stdlib]
    discovery = Discovery()
    passes = []
    for _ in range(20):
        started = time.perf_counter()
        result = discovery.run(stdlib)
        # A pass is still due while a target was deferred (or faulted) this pass.
        due = discovery.changed()
        passes.append(
            {
                "seconds": round(time.perf_counter() - started, 4),
                "pass_still_due": due,
                "selected": sum(r.outcome == "selected" for r in result),
            }
        )
        if not due:
            break
    targets = [(o.versions[0]["target"]["module"], o.versions[0]["target"]["symbol"]) for o in stdlib]
    started = time.perf_counter()
    native = _native.resolve_targets(targets, DEFAULT_DISCOVERY_BUDGET)
    held = time.perf_counter() - started
    unlimited_started = time.perf_counter()
    whole = _native.resolve_targets(targets, 10**9)
    unlimited = time.perf_counter() - unlimited_started
    states = {}
    for found in whole:
        states[found.state] = states.get(found.state, 0) + 1
    summary["stdlib"] = {
        "observations": len(stdlib),
        "passes_at_default_budget": passes,
        "one_native_call_at_default_budget_seconds": round(held, 4),
        "deferred_in_that_call": sum(f.state == "deferred" for f in native),
        "one_unbounded_native_call_seconds": round(unlimited, 4),
        "states_unbounded": states,
        "not_function": [
            [t, f.state, f.detail] for t, f in zip(targets, whole) if f.state != "function"
        ][:15],
    }
    out = SCRATCH / f"live-{platform.system().lower()}-{platform.machine()}.json"
    out.write_text(json.dumps(summary, indent=1))
    print(json.dumps({k: v for k, v in summary.items() if k != "fixtures"}, indent=1))
    for row in rows:
        print(f"{row['observation']:60} {row['outcome']:12} {row['selected']!s:5} {row['code'] or ''}")
        for state, code, detail in row["versions"]:
            if code:
                print(f"{'':64}{state} {code}: {detail}")
    print("wrote", out)


if __name__ == "__main__":
    main()
