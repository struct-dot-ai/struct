"""Manual benchmark: what a write to a watched module global costs the host, by key length.

Needs the release compiled module (`maturin develop --release`). From this
package's folder:

    .venv/bin/python -I scripts/live_watch_key_cost.py

Prints the best-of-15 nanoseconds per write, over 30 alternating writes, for a 64-byte and a 2 MB
key that no target looked up, with the module's dictionary unwatched and then watched. The dict
callback rejects a key longer than every name looked up there by its length, before hashing it,
so the watched cost should not grow with the key.
"""

import sys
import timeit
import types

from struct_sdk_native._native import Discovery

POINT = {
    "target": {"module": "_key_cost", "symbol": "run"},
    "at": {"event": "enter"},
    "capture": {},
    "emit": {"event": {"name": "e", "attributes": {}, "severity": "info", "requires": []}},
}


def per_write_ns(namespace: dict, key: str) -> float:
    """Best of 15 runs of 30 writes alternating between two values, so each is a real change."""
    values = [object(), object()]
    flip = [0]

    def write() -> None:
        flip[0] ^= 1
        namespace[key] = values[flip[0]]

    best = min(timeit.repeat(write, number=30, repeat=15))
    del namespace[key]
    return round(best / 30 * 1e9, 1)


def measure(namespace: dict) -> dict[str, float]:
    result = {}
    for label, size in (("short_64B", 64), ("long_2MB", 2 * 1024 * 1024)):
        key = "k" * size
        hash(key)  # Cached, as a key already in the dictionary would be.
        result[label + "_ns"] = per_write_ns(namespace, key)
    return result


module = types.ModuleType("_key_cost")
exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
sys.modules["_key_cost"] = module
print({"mode": "unwatched", **measure(module.__dict__)})
discovery = Discovery()
discovery.run([("run", True, [POINT])])
print({"mode": "watched", **measure(module.__dict__)})
discovery.close()
