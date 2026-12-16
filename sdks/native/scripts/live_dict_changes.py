"""Manual live check: dictionary changes drive rediscovery and capture, on the installed module.

Install the release wheel in a clean environment, then from outside the source
tree:

    python -I scripts/live_dict_changes.py

One `Discovery` stays across each change, and the script records every poll. Another program's dict watcher, where a case adds one,
polls `changed()` from its callback before CPython writes (below the 16-poll limit). After the write the script polls until the change is reported, runs discovery
again, installs a boundary read on the function it now selects and calls it, and calls the
replaced function too. It prints one JSON document and exits nonzero if a check fails. A watcher
registered before Struct's needs a fresh process, so that case runs in a child.
"""

import ctypes
import hashlib
import json
import subprocess
import sys
import types
from collections.abc import Callable

from struct_sdk_native import _native
from struct_sdk_native._native import Discovery
from struct_sdk_native.monitoring import BoundaryRead, BoundaryRequest, Installation

CALLBACK = ctypes.CFUNCTYPE(
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
)
API = ctypes.pythonapi
API.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
SOURCE = "def run(value):\n    return value + {}\n"


class Key(str):
    pass


def observations(module: str) -> list:
    point = {
        "target": {"module": module, "symbol": "run"},
        "at": {"event": "enter"},
        "capture": {},
        "emit": {
            "event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}
        },
    }
    return [("run", True, [point])]


def module(name: str, step: int) -> types.ModuleType:
    made = types.ModuleType(name)
    exec(SOURCE.format(step), made.__dict__)  # noqa: S102 — synthetic host module
    return made


def function(globals_: dict, step: int) -> types.FunctionType:
    scratch: dict = {}
    exec(SOURCE.format(step), scratch)  # noqa: S102 — synthetic host function
    return types.FunctionType(scratch["run"].__code__, globals_, "run")


def watcher(dictionary: dict, action: Callable[[], object]) -> Callable[[], None]:
    callback = CALLBACK(lambda *args: action() or 0)
    theirs = API.PyDict_AddWatcher(callback)
    API.PyDict_Watch(theirs, dictionary)

    def remove() -> None:
        API.PyDict_ClearWatcher(theirs)
        del keep[:]

    keep = [callback]
    return remove


def captured(name: str, generation: tuple, old: Callable[[int], int] | None) -> dict:
    """Install a boundary read on the generation discovery selected, then call the function
    `name.run` is now and the replaced one. The install refuses unless that generation is
    the live function's."""
    (target,) = _native.resolve_targets([(name, "run")], 100_000)
    read = (BoundaryRead("v", "args:value", (), "int"),)
    request = BoundaryRequest(name, "run", generation, {"enter": read})
    records: list = []
    installation = Installation()
    try:
        installed = installation.install([request], records.append)
        sys.modules[name].run(41)
        from_replacement = len(records)
        if old is not None:
            old(41)
        return {
            "installed": installed,
            "code_generation": list(generation),
            "matches_live_function": tuple(target.code_generation) == tuple(generation),
            "records_from_replacement": from_replacement,
            "records_from_replaced": len(records) - from_replacement,
        }
    finally:
        installation.remove()


def case(
    label: str,
    name: str,
    change: Callable[[], Callable],
    dictionary: dict | None = None,
) -> dict:
    """`change()` makes the change and returns the replaced function."""
    discovery = Discovery()
    offered = observations(name)
    first = discovery.run(offered)[0]
    before = captured(name, tuple(first.target.code_generation), None)["code_generation"]
    inside: list = []
    remove = None
    if dictionary is not None:
        remove = watcher(
            dictionary, lambda: inside.append([discovery.changed() for _ in range(3)])
        )
    try:
        old = change()
    finally:
        if remove is not None:
            remove()
    polls, unwatched, reported = 0, [], False
    while polls < 20 and not reported:
        polls += 1
        reported = discovery.changed()
        unwatched.append(list(discovery.unwatched or ()))
    selected = discovery.run(offered)[0]
    after = captured(name, tuple(selected.target.code_generation), old)
    unwatched_after = list(discovery.unwatched or ())
    # A change no shape shows keeps watching reported incomplete until it counts (16 polls).
    settle = 0
    while discovery.unwatched and settle < 16:
        settle += 1
        discovery.changed()
    result = {
        "case": label,
        "polls_inside_callback": inside,
        "polls_until_reported": polls if reported else None,
        "unwatched_while_polling": unwatched,
        "unwatched_after_capture": unwatched_after,
        "polls_until_watching_complete": settle,
        "code_generation_before": before,
        "rediscovery_outcome": selected.outcome,
        **after,
    }
    result["ok"] = bool(
        # The first callback runs before CPython writes; later ones (a clear followed by new
        # definitions) run after earlier writes landed.
        not any(inside[0] if inside else [])
        and reported
        and first.outcome == "selected"
        and selected.outcome == "selected"
        and after["matches_live_function"]
        and after["installed"]
        and after["records_from_replacement"] == 1
        and after["records_from_replaced"] == 0
        and after["code_generation"] != before
        and not discovery.unwatched
    )
    return result


def replacing(namespace: dict, step: int) -> Callable[[], Callable]:
    def replace() -> Callable:
        old = namespace["run"]
        namespace[Key("run")] = function(namespace, step)
        return old

    return replace


def main_cases() -> list:
    results = []
    for index, (label, later) in enumerate(
        (("replaced through a str subclass", False), ("the same, later watcher", True))
    ):
        name = f"_live_dict_{index}"
        sys.modules[name] = module(name, 0)
        namespace = sys.modules[name].__dict__
        results.append(
            case(label, name, replacing(namespace, 1), namespace if later else None)
        )

    name = "_live_dict_clear"
    sys.modules[name] = module(name, 0)
    namespace = sys.modules[name].__dict__

    def clear_and_define() -> Callable:
        old = namespace["run"]
        namespace.clear()
        exec(SOURCE.format(2), namespace)  # noqa: S102 — synthetic host module
        return old

    results.append(
        case("module cleared, later watcher", name, clear_and_define, namespace)
    )

    name = "_live_dict_modules"
    sys.modules[name] = module(name, 0)

    def replace_module() -> Callable:
        old = sys.modules[name].run
        sys.modules[name] = module(name, 3)
        return old

    results.append(
        case("sys.modules replaced, later watcher", name, replace_module, sys.modules)
    )
    return results


def first_watcher_case() -> dict:
    """Another program's dict watcher registered before Struct's, watching nothing else."""
    callback = CALLBACK(lambda *args: 0)
    theirs = API.PyDict_AddWatcher(callback)
    name = "_live_dict_first"
    sys.modules[name] = module(name, 0)
    try:
        return case(
            "watcher registered before Struct's",
            name,
            replacing(sys.modules[name].__dict__, 4),
        )
    finally:
        API.PyDict_ClearWatcher(theirs)


def main() -> None:
    if sys.argv[1:] == ["--first-watcher"]:
        print(json.dumps(first_watcher_case()))
        return
    child = subprocess.run(
        [sys.executable, "-I", __file__, "--first-watcher"],
        capture_output=True,
        text=True,
        check=False,
        timeout=60,
    )
    results = main_cases()
    if child.returncode == 0:
        results.append(json.loads(child.stdout))
    else:
        results.append(
            {
                "case": "watcher registered before Struct's",
                "ok": False,
                "stderr": child.stderr[-2000:],
            }
        )
    with open(_native.__file__, "rb") as extension:
        digest = hashlib.sha256(extension.read()).hexdigest()
    verified = all(result["ok"] for result in results)
    print(
        json.dumps(
            {
                "python": sys.version,
                "extension_path": _native.__file__,
                "extension_sha256": digest,
                "cases": results,
                "verified": verified,
            },
            indent=2,
        )
    )
    if not verified:
        sys.exit(1)


if __name__ == "__main__":
    main()
