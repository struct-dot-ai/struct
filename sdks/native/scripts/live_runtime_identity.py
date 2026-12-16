"""Definitions carry their runtime: the real compiler, artifacts and installer, end to end.

Run with the release extension built in place (`maturin develop --release`), on CPython 3.12:

    uv run --no-sync python scripts/live_runtime_identity.py --revision <git SHA>

It compiles the shared Node fixtures and a synthetic Python definition through the binding,
checks refusals and artifact revalidation, and drives the real `Installer` with a Node-only
Observation and a Node-then-Python one. No network, OTel or customer data.
Each step prints `ok` with what it saw, or raises.
"""

import argparse
import json
import platform
import sys
import types
from pathlib import Path

from struct_sdk_native import _native, plans, sil
from struct_sdk_native._native import Installer

CONTRACTS = Path(__file__).resolve().parents[3] / "contracts/sil"


def step(name, detail):
    print(f"ok  {name}: {detail}")


def compiled_document(document: dict, chunk_size: int) -> list:
    chunks = []
    sil.compile_document(json.dumps(document).encode(), chunks.extend, chunk_size=chunk_size)
    return chunks


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    revision = parser.parse_args().revision
    print(f"revision {revision}; Python {platform.python_version()} on {platform.platform()}")
    print(f"extension {_native.__file__}; {sil.compiler_status()}")

    # 1. The Node example, with `runtime` first and last, one observation per chunk.
    example = json.loads((CONTRACTS / "examples/valid/node-functions.json").read_text())
    last = {"observations": example["observations"], "version": "0.1.0", "runtime": "node"}
    first = compiled_document(example, 1)
    second = compiled_document(last, 1)
    vectors = {
        vector["name"]: vector
        for vector in json.loads((CONTRACTS / "identity/identity-vectors.json").read_text())
    }
    for one, other, written in zip(first, second, example["observations"], strict=True):
        alone = sil.compile_definition(
            json.dumps(written["versions"][0]["definition"]).encode(), runtime="node"
        )
        digests = {one.versions[0].definition.content_digest, other.versions[0].definition.content_digest}
        assert digests == {alone.content_digest}, (one.id, digests)
        assert json.loads(alone.normalized_json)["runtime"] == "node"
        assert vectors[f"node-functions/{one.id}/0"]["content_digest"] == alone.content_digest
    step("node example", f"{len(first)} observations; runtime first and last give the vector digests")

    # 2. What each runtime refuses, with the new diagnostic.
    invalid = CONTRACTS / "examples/invalid"
    cases = json.loads((invalid / "cases.json").read_text())
    for case in cases:
        if case["code"] != "unsupported_on_runtime":
            continue
        try:
            sil.validate_document((invalid / case["file"]).read_bytes())
        except sil.SilRefused as refused:
            codes = {problem.code for problem in refused.diagnostics}
            paths = [problem.path for problem in refused.diagnostics]
            assert codes == {"unsupported_on_runtime"}, (case["file"], codes)
            step(f"refused {case['file']}", ", ".join(paths))
        else:
            raise AssertionError(f"{case['file']} compiled")

    # 3. Artifacts: each runtime's revalidates; relabelled, unknown or missing runtimes don't.
    app = types.ModuleType("_struct_live_runtime_identity")
    exec("def run(value):\n    return value\n", app.__dict__)  # noqa: S102 — fixed synthetic function
    sys.modules[app.__name__] = app
    emit = {"metrics": [{"name": "run.count", "type": "counter", "unit": "{call}", "value": 1}]}
    python_source = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"}, "emit": emit}
    node_source = {"target": {"module": "@acme/agent/src/run.ts", "symbol": "run"}, "at": {"event": "return"}, "emit": emit}
    python = sil.compile_definition(json.dumps(python_source).encode())
    node = sil.compile_definition(json.dumps(node_source).encode(), runtime="node")
    python_artifact = python.new_artifact().artifact_json
    node_artifact = node.new_artifact().artifact_json
    for artifact in (python_artifact, node_artifact):
        sil.prepare_definition(artifact.encode())
    for label, changed in [
        ("relabelled python", node_artifact.replace('"runtime":"node"', '"runtime":"python"')),
        ("relabelled node", python_artifact.replace('"runtime":"python"', '"runtime":"node"')),
        ("unknown", node_artifact.replace('"runtime":"node"', '"runtime":"ruby"')),
        ("missing", node_artifact.replace(',"runtime":"node"', "")),
    ]:
        try:
            sil.prepare_definition(changed.encode())
        except sil.SilRefused as refused:
            step(f"artifact {label}", refused.diagnostics[0].code)
        else:
            raise AssertionError(f"{label} artifact revalidated")
    assert plans.lower(node).reason == "unsupported_capability"
    assert plans.lower(python).plan is not None
    step("lowering", "node definition: unsupported_capability; python definition: a plan")

    # 4. The real installer: Node only, then Node offered before Python.
    def record(*members):
        return json.dumps({
            "kind": "observation", "observationId": "unused", "incarnation": "i1", "stopSerial": 0,
            "baselineRevision": 1, "enabled": True,
            "memberships": [
                {"token": token, "definitionId": definition, "retirementGeneration": 0,
                 "owner": {"kind": "baseline"}}
                for token, definition in members
            ],
        }).encode()

    definitions = {
        "dn": json.dumps({"kind": "definition", "artifact": json.loads(node_artifact)}).encode(),
        "dp": json.dumps({"kind": "definition", "artifact": json.loads(python_artifact)}).encode(),
    }
    installer = Installer()
    installer.receive({"node.only": record(("t", "dn")), "node.then.python": record(("t1", "dn"), ("t2", "dp"))}, definitions)
    installer.fence()
    installer.prepare()
    before = installer.targets_looked
    assert installer.refresh()
    looked = installer.targets_looked - before
    installer.owe(["node.only", "node.then.python"])
    installer.fence()
    installer.prepare()
    refreshed = installer.refresh()
    _, health, _, raised = installer.select_owed(live_owners=set(), looked=refreshed, native_only=False, scope="scope")
    changes, _, _ = installer.pending_changes()
    assert raised is None
    node_health = [(op[0], op[2]) for op in health if op[0].split(":")[1] == "node.only"]
    selected = {identifier: [item[2] for item in items] for identifier, _, items in changes}
    assert looked == 1, looked
    assert node_health == [("binding:node.only:baseline", "unsupported_capability")], node_health
    assert "node.only" not in selected and selected["node.then.python"] == [("t2", "dp", None)], selected
    step("installer", f"targets looked at: {looked}; node.only {node_health[0][1]}; node.then.python selects {selected['node.then.python'][0][1]}")
    print("all steps passed")


if __name__ == "__main__":
    main()
