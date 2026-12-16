"""Manual benchmark: what a namespace scan for wanted names costs, by name length.

Needs the release compiled module (`maturin develop --release`). From this
package's folder:

    .venv/bin/python -I scripts/live_name_scan_cost.py

For each length from 8 to 128 bytes, a module holds 10,000 ASCII globals of that length, and 64
targets of the same length are resolved in it 100 times (`resolve_targets`). The targets are
absent, so every key is looked up: the worst case for `dict.rs:scan_names`, which skips keys of
other lengths. Prints the best of 5 rounds in milliseconds per 100 scans.
"""

import sys
import time
import types

from struct_sdk_native._native import resolve_targets

KEYS = 10_000
WANTED = 64
SCANS = 100


def main() -> None:
    for length in (8, 16, 32, 64, 128):
        module = types.ModuleType(f"_scan_cost_{length}")
        for index in range(KEYS):
            setattr(module, f"k{index:0{length - 1}d}", index)
        sys.modules[module.__name__] = module
        try:
            targets = [(module.__name__, f"w{index:0{length - 1}d}") for index in range(WANTED)]
            best = float("inf")
            for _ in range(5):
                began = time.perf_counter()
                for _ in range(SCANS):
                    resolve_targets(targets, 10**9)
                best = min(best, time.perf_counter() - began)
        finally:
            del sys.modules[module.__name__]
        print(f"{length:4d}-byte names: {best * 1000:7.1f} ms per {SCANS} scans")


if __name__ == "__main__":
    main()
