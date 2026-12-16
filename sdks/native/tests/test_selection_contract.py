"""`contracts/sil/selection/cases.json` through the real compiler and the real selection.

Each candidate is compiled by `sil-core` into the normalized definition a process receives, and the
case's synthetic code facts stand in for loaded code. Skipped without the compiled module, unless CI
says it must be there.
"""

import json
import os
from pathlib import Path

import pytest
from struct_sdk_native import sil

if not sil.compiler_status().available:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_COMPILED") or os.environ.get(
        "STRUCT_SDK_NATIVE_REQUIRE_ADAPTER"
    ):
        raise RuntimeError(
            f"the compiled module is required here: {sil.compiler_status()}"
        )
    pytest.skip("needs the compiled module", allow_module_level=True)

from struct_sdk_native._native import LoadedTarget, select_versions

CASES = json.loads(
    (
        Path(__file__).resolve().parents[3] / "contracts/sil/selection/cases.json"
    ).read_text()
)


def normalized(candidate: dict) -> dict:
    compiled = sil.compile_definition(json.dumps(candidate).encode())
    return json.loads(compiled.normalized_json)["definition"]


def synthetic(facts: dict):
    """The fixture's facts: one entry per loaded target, with its parameters and any flag."""

    def lookup(module: str, symbol: str) -> LoadedTarget:
        fact = facts.get(f"{module}:{symbol}")
        if fact is None:
            return LoadedTarget("pending", "not loaded")
        if fact.get("ambiguous"):
            return LoadedTarget("ambiguous", "fixture")
        if fact.get("unsupported"):
            return LoadedTarget("unsupported", "fixture")
        names = list(fact["parameters"])
        return LoadedTarget("function", parameters=names, locals=names)

    return lookup


@pytest.mark.parametrize("case", CASES, ids=[case["name"] for case in CASES])
def test_selection_case(case):
    report = select_versions(
        [normalized(candidate) for candidate in case["candidates"]],
        enabled=case["enabled"],
        facts=synthetic(case["facts"]),
        observation_id=case["name"],
    )

    assert (report.outcome, report.selected_index, report.code) == (
        case["expected_outcome"],
        case["selected_index"],
        case["expected_code"],
    )
