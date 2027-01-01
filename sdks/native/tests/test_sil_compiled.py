"""The compiled SIL compiler, through its Python surface, against the shared contract fixtures.

Skipped on the pure project. CI sets STRUCT_SDK_NATIVE_REQUIRE_COMPILED so that these can't quietly
stop running there. The release workflow checks the identity vectors again
on every real wheel.
"""

import gc
import json
import os
import re
import struct
import subprocess
import sys
import threading
import warnings
from pathlib import Path

import pytest
from struct_sdk_native import sil

if not sil.compiler_status().available:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_COMPILED"):
        raise RuntimeError(f"the compiled module is required here: {sil.compiler_status()}")
    pytest.skip("needs the compiled module", allow_module_level=True)

CONTRACTS = Path(__file__).resolve().parents[3] / "contracts/sil"
INVALID = CONTRACTS / "examples/invalid"
RUBY_BOUNDARIES = CONTRACTS / "examples/compiler-only/ruby-boundary-events.json"
RUBY_COUNTS = CONTRACTS / "examples/ruby/ruby-collection-counts.json"
VALID = sorted(
    path
    for directory in ("valid", "compiler-only")
    for path in (CONTRACTS / "examples" / directory).glob("*.json")
)
CASES = json.loads((INVALID / "cases.json").read_text())
VECTORS = [
    vector for vector in json.loads((CONTRACTS / "identity/identity-vectors.json").read_text())
    if vector["name"] != "ruby-boundary-events/checkout.failed/0"
]


def _fixture_artifacts() -> list[dict]:
    """The artifact examples, and the definition records in both config packages."""
    artifacts = [
        json.loads(path.read_text())
        for path in sorted((CONTRACTS / "identity").glob("definition-artifact*.example.json"))
    ]
    for package in ("full", "changes"):
        for line in (CONTRACTS / "config" / package / "payload.jsonl").read_text().splitlines():
            record = json.loads(line)
            if record["kind"] == "definition":
                artifacts.append(record["artifact"])
    return artifacts


ARTIFACTS = _fixture_artifacts()

DEFINITION = {
    "target": {"module": "m", "symbol": "f"},
    "at": {"event": "enter"},
    "emit": {"event": {"name": "e"}},
}


def _observation(id: str, name: str = "e") -> dict:
    definition = {**DEFINITION, "emit": {"event": {"name": name}}}
    # A different target per observation, so that no two of them claim one span target.
    definition["target"] = {"module": "m", "symbol": id}
    return {"id": id, "description": "d", "versions": [{"definition": definition}]}


def _document(*observations: object) -> bytes:
    return json.dumps(
        {"version": "0.1.0", "runtime": "python", "observations": list(observations)}
    ).encode()


def _same(left: object, right: object) -> bool:
    """Equal with the type kept. Python alone says 1 == 1.0, True == 1 and 0.0 == -0.0."""
    if type(left) is not type(right):
        return False
    if isinstance(left, float):
        return struct.pack(">d", left) == struct.pack(">d", right)
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(_same(left[key], right[key]) for key in left)
    if isinstance(left, list):
        return len(left) == len(right) and all(map(_same, left, right))
    return left == right


def _compile(data: bytes, **options) -> list:
    handed_over: list = []
    count = sil.compile_document(data, handed_over.extend, **options)
    assert count == len(handed_over)
    return handed_over


def _refusal(call, *args) -> sil.SilRefused:
    with pytest.raises(sil.SilRefused) as raised:
        call(*args)
    return raised.value


def test_the_status_names_what_the_fixtures_use():
    status = sil.compiler_status()

    assert status.reason is None
    assert status.language_version == "0.1.0"
    assert status.normalization_version == "sil-normalized/1"
    assert status.artifact_format == "sil-definition/1"


@pytest.mark.parametrize("path", VALID, ids=lambda path: path.name)
def test_every_valid_example_is_accepted(path):
    data = path.read_bytes()
    authored = json.loads(data)

    observations = _compile(data)

    assert sil.validate_document(data) == len(authored["observations"]) == len(observations)
    for compiled, written in zip(observations, authored["observations"], strict=True):
        assert compiled.id == written["id"]
        assert compiled.description == written["description"]
        assert compiled.enabled is written.get("enabled", True)
        assert len(compiled.versions) == len(written["versions"])
        for version, entry in zip(compiled.versions, written["versions"], strict=True):
            assert version.description == entry.get("description")
            assert version.retire_at == entry.get("retire_at")
            alone = sil.compile_definition(json.dumps(entry["definition"]).encode(), runtime=authored["runtime"])
            assert version.definition.content_digest == alone.content_digest
            assert version.definition.normalized_json == alone.normalized_json


def test_there_are_cases_at_every_stage():
    assert {case["stage"] for case in CASES} == {"parse", "schema", "semantic"}
    assert VALID and VECTORS and ARTIFACTS


@pytest.mark.parametrize("case", CASES, ids=lambda case: case["file"])
@pytest.mark.parametrize("call", [sil.validate_document, _compile])
def test_every_invalid_case_is_refused_with_its_stage_and_code(case, call):
    data = (INVALID / case["file"]).read_bytes()

    diagnostics = _refusal(call, data).diagnostics

    assert diagnostics
    for problem in diagnostics:
        assert (problem.stage, problem.code) == (case["stage"], case["code"])
        assert problem.message
        if case["stage"] == "parse":
            assert problem.path is None
            assert problem.line >= 1 and problem.column >= 1 and problem.offset >= 0
        else:
            assert problem.path is not None
            assert problem.line is problem.column is problem.offset is None


@pytest.mark.parametrize("vector", VECTORS, ids=lambda vector: vector["name"])
def test_every_identity_vector_is_reproduced(vector):
    compiled = sil.compile_definition(json.dumps(vector["definition"]).encode(), runtime=vector["runtime"])

    assert compiled.content_digest == vector["content_digest"]
    assert compiled.runtime == compiled.requirements.runtime == vector["runtime"]
    assert _same(json.loads(compiled.normalized_json), vector["normalized"])


def test_the_runtime_is_part_of_a_definitions_identity():
    definition = json.dumps({
        "target": {"module": "@acme/agent/src/run.ts", "symbol": "run"},
        "at": {"event": "enter"},
        "emit": {"event": {"name": "run.started"}},
    }).encode()
    compiled = sil.compile_definition(definition, runtime="node")
    assert json.loads(compiled.normalized_json)["runtime"] == "node"
    assert json.loads(compiled.new_artifact().artifact_json)["requirements"]["runtime"] == "node"
    with pytest.raises(sil.SilRefused) as refused:
        sil.compile_definition(definition)
    assert [problem.code for problem in refused.value.diagnostics] == ["unsupported_on_runtime"]
    with pytest.raises(sil.SilRefused) as refused:
        sil.compile_definition(definition, runtime="ruby")
    assert [(problem.code, problem.path) for problem in refused.value.diagnostics] == [
        ("unsupported_on_runtime", "/target/module"),
        ("unsupported_on_runtime", "/target/source_proof"),
    ]
    with pytest.raises(ValueError):
        sil.compile_definition(definition, runtime="unknown")  # type: ignore[arg-type]


def _ruby_boundary(index: int = 0) -> dict:
    document = json.loads(RUBY_BOUNDARIES.read_bytes())
    return document["observations"][index]["versions"][0]["definition"]


def test_ruby_refuses_a_legacy_escaping_error_artifact():
    raw = (CONTRACTS / "identity/ruby-unwind.artifact.json").read_bytes()
    refusal = _refusal(sil.prepare_definition, raw)
    assert [(d.stage, d.code, d.path) for d in refusal.diagnostics] == [
        ("semantic", "unsupported_on_runtime", "/at")
    ]


@pytest.mark.parametrize("at", [
    {"event": "did_not_finish_normally"},
    {"event": "return", "label": "did not finish normally"},
])
def test_ruby_does_not_support_a_did_not_finish_point_or_label(at):
    definition = _ruby_boundary(1)
    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = json.loads(compiled.new_artifact().artifact_json)
    definition["at"] = artifact["definition"]["at"] = at

    authored = _refusal(lambda: sil.compile_definition(json.dumps(definition).encode(), runtime="ruby"))
    stored = _refusal(sil.prepare_definition, json.dumps(artifact).encode())
    for refusal in (authored, stored):
        assert {(d.stage, d.code) for d in refusal.diagnostics} == {("schema", "json_schema")}


@pytest.mark.parametrize("name", ["did not finish normally", "acme.checkout.DID_NOT_FINISH"])
def test_ruby_rejects_an_incomplete_method_as_an_event_name(name):
    definition = _ruby_boundary(1)
    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = json.loads(compiled.new_artifact().artifact_json)
    definition["emit"]["event"]["name"] = artifact["definition"]["emit"]["event"]["name"] = name

    authored = _refusal(lambda: sil.compile_definition(json.dumps(definition).encode(), runtime="ruby"))
    stored = _refusal(sil.prepare_definition, json.dumps(artifact).encode())
    for refusal in (authored, stored):
        assert [(d.stage, d.code, d.path) for d in refusal.diagnostics] == [
            ("semantic", "unsupported_on_runtime", "/emit/event/name"),
        ]


@pytest.mark.parametrize(
    ("changes", "path"),
    [
        pytest.param({"when": {"gt": [{"field": "units"}, 0]}}, "/when", id="condition"),
        pytest.param(
            {"emit": {"event": {
                "name": "acme.checkout.started",
                "attributes": {"acme.units": {"field": "units"}},
                "requires": ["units"],
            }}},
            "/emit",
            id="required-attribute",
        ),
        pytest.param(
            {
                "start": {"at": {"event": "enter"}},
                "end": {"events": ["return", "unwind"]},
                "on": [{"at": {"event": "return"}, "emit": {"event": {"name": "acme.checkout.finished"}}}],
            },
            "/at",
            id="paired",
        ),
        pytest.param(
            {"emit": {"metrics": [{"type": "counter", "name": "acme.checkout.count", "unit": "1", "value": 1}]}},
            "/emit",
            id="counter",
        ),
        pytest.param(
            {"emit": {
                "event": {"name": "acme.checkout.started"},
                "metrics": [{"type": "counter", "name": "acme.checkout.count", "unit": "1", "value": 1}],
            }},
            "/emit",
            id="event-and-counter",
        ),
        pytest.param(
            {"emit": {
                "event": {"name": "acme.checkout.started"},
                "span_update": {"target": "current", "attributes": {"acme.stage": "started"}},
            }},
            "/emit",
            id="event-and-span-update",
        ),
        pytest.param(
            {"capture": {"units": {"read": {"literal": 1}, "type": "int"}}},
            "/capture/units",
            id="literal-read",
        ),
        pytest.param(
            {"capture": {"units": {
                "type": "int",
                "read": {
                    "if": {"present": {"path": "args['units']"}},
                    "then": "args['units']",
                    "else": {"literal": 0},
                },
            }}},
            "/capture/units",
            id="conditional-read",
        ),
        pytest.param(
            {"emit": {"event": {"name": "acme.checkout.started", "attributes": {"acme.units": 1}}}},
            "/emit",
            id="literal-attribute",
        ),
    ],
)
def test_ruby_refuses_unsupported_authored_and_stored_shapes(changes, path):
    definition = _ruby_boundary()
    target = definition["target"]
    if "start" in changes:
        definition = {"target": target}
    definition.update(changes)
    raw = json.dumps(definition).encode()
    authored = _refusal(lambda: sil.compile_definition(raw, runtime="ruby"))

    python = {**definition, "target": {"module": "acme.checkout", "symbol": "Checkout.quote"}}
    built = sil.compile_definition(json.dumps(python).encode()).new_artifact()
    artifact = json.loads(built.artifact_json)
    artifact["requirements"]["runtime"] = "ruby"
    artifact["definition"]["target"] = target
    stored = _refusal(sil.prepare_definition, json.dumps(artifact).encode())

    for refusal in (authored, stored):
        assert [(d.stage, d.code, d.path) for d in refusal.diagnostics] == [
            ("semantic", "unsupported_on_runtime", path)
        ]


@pytest.mark.parametrize(
    ("index", "field"), [(0, "units"), (1, "value"), (0, None)],
    ids=["bool-argument", "bool-result", "no-fields"],
)
def test_ruby_optional_event_fields_round_trip(index, field):
    definition = _ruby_boundary(index)
    if field is None:
        del definition["capture"]
        del definition["emit"]["event"]["attributes"]
    else:
        definition["capture"][field]["type"] = "bool"

    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = compiled.new_artifact()
    normalized = json.loads(artifact.artifact_json)["definition"]
    assert normalized["emit"]["event"]["requires"] == []
    if field is None:
        assert normalized["capture"] == normalized["emit"]["event"]["attributes"] == {}
    else:
        assert normalized["capture"][field]["type"] == "bool"
    sil.prepare_definition(artifact.artifact_json.encode())


@pytest.mark.parametrize(
    ("index", "normalized"),
    [
        (0, {"root": "args", "steps": [["key", "items"], ["stored", "count"]]}),
        (1, {"root": "result", "steps": [["stored", "count"]]}),
    ],
    ids=["entry-argument", "produced-value"],
)
def test_ruby_collection_count_round_trips_as_an_integer(index, normalized):
    document = json.loads(RUBY_COUNTS.read_bytes())
    definition = document["observations"][index]["versions"][0]["definition"]
    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = compiled.new_artifact()
    stored = json.loads(artifact.artifact_json)["definition"]["capture"]["item_count"]
    assert stored["read"] == normalized
    assert stored["type"] == "int"
    sil.prepare_definition(artifact.artifact_json.encode())

    capture = definition["capture"]["item_count"]
    capture["read"] = capture["read"].removesuffix(".count")
    direct = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    assert direct.content_digest != compiled.content_digest


@pytest.mark.parametrize(
    ("read", "steps", "kind"),
    [
        ("result.size", [["stored", "size"]], "int"),
        ("result.length", [["stored", "length"]], "int"),
        ("result['count']", [["key", "count"]], "int"),
        ("result.orders.count", [["stored", "orders"], ["stored", "count"]], "int"),
        ("result.count.value", [["stored", "count"], ["stored", "value"]], "int"),
        ("result.count", [["stored", "count"]], "bool"),
    ],
    ids=["size", "length", "key", "nested", "followed-by-a-read", "wrong-type"],
)
def test_ruby_refuses_other_collection_reads_in_source_and_stored_artifacts(read, steps, kind):
    definition = _ruby_boundary(1)
    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = json.loads(compiled.new_artifact().artifact_json)
    definition["capture"]["value"] = {"read": read, "type": kind}
    artifact["definition"]["capture"]["value"] = {"read": {"root": "result", "steps": steps}, "type": kind}

    authored = _refusal(lambda: sil.compile_definition(json.dumps(definition).encode(), runtime="ruby"))
    stored = _refusal(sil.prepare_definition, json.dumps(artifact).encode())
    for refusal in (authored, stored):
        assert [(d.stage, d.code, d.path) for d in refusal.diagnostics] == [
            ("semantic", "unsupported_on_runtime", "/capture/value"),
        ]


def test_ruby_collection_count_is_not_a_method_call():
    definition = _ruby_boundary(1)
    definition["capture"]["value"]["read"] = "result.count()"
    refusal = _refusal(lambda: sil.compile_definition(json.dumps(definition).encode(), runtime="ruby"))
    assert any(d.code == "unsupported_read" for d in refusal.diagnostics)


def test_ruby_requires_proof_and_rejects_a_changed_stored_site():
    definition = _ruby_boundary()
    compiled = sil.compile_definition(json.dumps(definition).encode(), runtime="ruby")
    artifact = json.loads(compiled.new_artifact().artifact_json)
    artifact["definition"]["target"]["source_proof"]["site_sha256"] = "e" * 64
    stored = _refusal(sil.prepare_definition, json.dumps(artifact).encode())
    assert [(d.stage, d.code) for d in stored.diagnostics] == [("schema", "invalid_definition_artifact")]

    del definition["target"]["source_proof"]
    authored = _refusal(lambda: sil.compile_definition(json.dumps(definition).encode(), runtime="ruby"))
    assert [(d.stage, d.code) for d in authored.diagnostics] == [("schema", "json_schema")]


@pytest.mark.parametrize(
    "case",
    (
        "two-event-attributes", "one-preview-counter", "three-event-attributes", "mixed-outputs",
        "two-preview-counters", "wrong-counter-kind", "wrong-counter-unit", "missing-label",
        "extra-label", "empty-preview-id", "empty-observation-id", "metric-local-condition",
    ),
)
def test_go_output_bounds_apply_to_source_and_stored_definitions(case):
    path = CONTRACTS / "examples/compiler-only/go-prepared-entry.json"
    event, counting_copy = json.loads(path.read_text())["observations"]
    definition = event["versions"][0]["definition"]
    attrs = definition["emit"]["event"]["attributes"]
    attrs["acme.attempt"] = {"field": "attempt"}
    preview = counting_copy["versions"][0]["definition"]["emit"]
    metric = preview["metrics"][0]
    labels = metric["attributes"]
    if case not in ("two-event-attributes", "three-event-attributes", "mixed-outputs"):
        definition["emit"] = preview

    def compile_go():
        return sil.compile_definition(json.dumps(definition).encode(), runtime="go")

    compiled = compile_go()
    artifact = json.loads(compiled.new_artifact().artifact_json)
    if case in ("two-event-attributes", "one-preview-counter"):
        sil.prepare_definition(json.dumps(artifact).encode())
        assert artifact["content_digest"] == compiled.content_digest
        assert artifact["definition"] == json.loads(compiled.normalized_json)["definition"]
        return

    match case:
        case "three-event-attributes":
            attrs["acme.again"] = {"field": "retry"}
        case "mixed-outputs":
            definition["emit"].update(preview)
        case "two-preview-counters":
            preview["metrics"].append(metric)
        case "wrong-counter-kind":
            metric["type"] = "gauge"
        case "wrong-counter-unit":
            metric["unit"] = "1"
        case "missing-label":
            del labels["observation_preview.output"]
        case "extra-label":
            labels["acme.extra"] = "literal"
        case "empty-preview-id":
            labels["observation_preview.id"] = ""
        case "empty-observation-id":
            labels["observation_preview.observation_id"] = ""
        case "metric-local-condition":
            metric["when"] = definition["when"]

    artifact["definition"]["emit"] = definition["emit"]
    for refusal in (_refusal(compile_go), _refusal(sil.prepare_definition, json.dumps(artifact).encode())):
        assert [(d.stage, d.code, d.path) for d in refusal.diagnostics] == [
            ("semantic", "unsupported_on_runtime", "/emit")
        ]


def _vector_with(digest: str) -> dict:
    return next(vector for vector in VECTORS if vector["content_digest"] == digest)


@pytest.mark.parametrize("example", ARTIFACTS, ids=lambda artifact: artifact["definition_id"])
def test_a_new_artifact_has_the_contract_shape_with_fresh_opaque_ids(example):
    vector = _vector_with(example["content_digest"])
    compiled = sil.compile_definition(json.dumps(vector["definition"]).encode(), runtime=vector["runtime"])

    first, second = compiled.new_artifact(), compiled.new_artifact()
    built = json.loads(first.artifact_json)

    assert first.content_digest == example["content_digest"]
    assert compiled.requirements.runtime == example["requirements"]["runtime"]
    assert compiled.requirements.points == example["requirements"]["points"]
    assert compiled.requirements.read_roots == example["requirements"]["read_roots"]
    assert compiled.requirements.capabilities == example["requirements"].get("capabilities", [])
    assert compiled.output_paths == [output["action_path"] for output in example["outputs"]]
    assert built.keys() == example.keys()
    assert re.fullmatch("def_[0-9a-f]{32}", first.definition_id)
    assert first.definition_id != second.definition_id
    assert first.definition_id != example["definition_id"]
    assert first.definition_id[4:] not in compiled.content_digest
    assert built["definition_id"] == first.definition_id
    assert built["outputs"] == [
        {"output_id": output.output_id, "action_path": output.action_path}
        for output in first.outputs
    ]
    for output, other in zip(first.outputs, second.outputs, strict=True):
        assert re.fullmatch("out_[0-9a-f]{32}", output.output_id)
        assert output.output_id != other.output_id
    expected = {
        key: value for key, value in example.items() if key not in {"definition_id", "outputs"}
    }
    assert _same({key: built[key] for key in expected}, expected)


def test_normalized_text_tells_apart_what_python_equality_cannot():
    def compiled(value: float):
        definition = {
            **DEFINITION,
            "at": {"event": "return"},
            "capture": {"weight": {"read": "result['weight']", "type": "float"}},
            "when": {"lt": [{"field": "weight"}, value]},
        }
        return sil.compile_definition(json.dumps(definition).encode())

    assert compiled(1).normalized_json != compiled(1.0).normalized_json
    assert compiled(0.0).normalized_json != compiled(-0.0).normalized_json
    assert compiled(1).content_digest != compiled(1.0).content_digest
    assert compiled(1.0).normalized_json == compiled(1.0).normalized_json


def test_a_definition_refusal_has_paths_relative_to_the_definition():
    definition = {**DEFINITION, "emit": {"event": {"name": "struct.x"}}}

    problems = _refusal(sil.compile_definition, json.dumps(definition).encode()).diagnostics

    assert [(problem.code, problem.path) for problem in problems] == [
        ("reserved_name", "/emit/event/name")
    ]


def test_a_definition_that_is_not_json_is_refused_at_its_position():
    problem = _refusal(sil.compile_definition, b'{\n "a": NaN}').diagnostics[0]

    assert (problem.code, problem.stage, problem.line, problem.column) == (
        "non_json_number",
        "parse",
        2,
        7,
    )
    assert "non_json_number" in repr(problem) and "2:7" in repr(problem)


def test_chunks_arrive_in_order_and_at_most_the_asked_size():
    observations = [_observation(f"o{index}") for index in range(7)]
    chunks: list = []

    count = sil.compile_document(_document(*observations), chunks.append, chunk_size=3)

    assert count == 7
    assert [len(chunk) for chunk in chunks] == [3, 3, 1]
    assert [item.index for chunk in chunks for item in chunk] == list(range(7))
    assert [item.id for chunk in chunks for item in chunk] == [f"o{index}" for index in range(7)]


def test_a_document_smaller_than_a_chunk_is_only_handed_over_once_it_has_passed():
    data = _document(_observation("a"), _observation("b", "struct.x"))
    chunks: list = []

    _refusal(sil.compile_document, data, chunks.append)

    assert chunks == []


def test_a_full_chunk_is_handed_over_even_when_a_later_problem_refuses_the_document():
    data = json.dumps(
        {"observations": [_observation("a"), _observation("b")], "version": "nope", "runtime": "python"}
    ).encode()
    chunks: list = []

    problems = _refusal(lambda: sil.compile_document(data, chunks.append, chunk_size=2))

    assert [len(chunk) for chunk in chunks] == [2]
    assert problems.diagnostics[0].code == "json_schema"


async def _async_callback(chunk: list) -> None:
    raise AssertionError("never runs")


def _generator_callback(chunk: list):
    raise AssertionError("never runs")
    yield


async def _async_generator_callback(chunk: list):
    raise AssertionError("never runs")
    yield


@pytest.mark.parametrize(
    "on_chunk",
    [_async_callback, _generator_callback, _async_generator_callback, lambda chunk: len(chunk)],
)
def test_a_callback_that_returns_anything_is_refused_rather_than_losing_chunks(on_chunk):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        with pytest.raises(TypeError, match="must return None"):
            sil.compile_document(_document(_observation("a")), on_chunk)
        gc.collect()

    assert [str(warning.message) for warning in caught] == []


@pytest.mark.parametrize(
    ("breakage", "expected"),
    [
        ("sys.modules['struct_sdk_native.sil'] = None", "ModuleNotFoundError"),
        ("import struct_sdk_native.sil as s; del s.SilRefused", "AttributeError"),
    ],
)
def test_an_exception_class_that_cannot_be_found_is_raised_not_a_process_abort(breakage, expected):
    # PyO3's import_exception! panics here, in a place where a panic aborts the process.
    script = (
        "import sys, importlib\n"
        "native = importlib.import_module('struct_sdk_native._native')\n"
        f"{breakage}\n"
        "try:\n"
        "    native.sil_validate_document(b'{')\n"
        "except Exception as error:\n"
        "    print(type(error).__name__)\n"
    )

    result = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, check=False
    )

    assert (result.returncode, result.stdout.strip()) == (0, expected), result.stderr


def test_an_empty_document_calls_nothing():
    chunks: list = []

    assert sil.compile_document(_document(), chunks.append) == 0
    assert chunks == []


def test_chunks_handed_over_before_a_late_refusal_were_provisional():
    data = _document(_observation("a"), _observation("b"), _observation("c", "struct.x"))
    chunks: list = []

    problems = _refusal(lambda: sil.compile_document(data, chunks.append, chunk_size=1))

    assert [chunk[0].id for chunk in chunks] == ["a", "b"]
    assert [problem.path for problem in problems.diagnostics] == [
        "/observations/2/versions/0/definition/emit/event/name"
    ]


def test_a_parse_problem_after_every_observation_replaces_a_success():
    data = _document(_observation("a"))[:-2] + b",NaN]}"
    chunks: list = []

    problem = _refusal(lambda: sil.compile_document(data, chunks.append, chunk_size=1)).diagnostics

    assert [item.code for item in problem] == ["non_json_number"]
    assert len(chunks) == 1


@pytest.mark.parametrize("error", [ValueError("mine"), KeyboardInterrupt()])
def test_a_callback_that_raises_is_not_called_again_and_its_exception_comes_back(error):
    data = _document(*[_observation(f"o{index}") for index in range(5)])
    calls: list = []

    def on_chunk(chunk: list) -> None:
        calls.append(chunk)
        raise error

    with pytest.raises(type(error)) as raised:
        sil.compile_document(data, on_chunk, chunk_size=2)

    assert raised.value is error
    assert len(calls) == 1


def test_a_callback_failure_on_the_last_chunk_is_not_lost():
    def on_chunk(chunk: list) -> None:
        raise ValueError("mine")

    with pytest.raises(ValueError, match="mine"):
        sil.compile_document(_document(_observation("a")), on_chunk)


@pytest.mark.parametrize("size", [0, -1])
def test_a_chunk_size_below_one_is_refused(size):
    with pytest.raises((ValueError, OverflowError)):
        sil.compile_document(_document(), lambda chunk: None, chunk_size=size)


def test_a_huge_chunk_size_allocates_nothing_up_front():
    assert sil.compile_document(_document(), lambda chunk: None, chunk_size=2**62) == 0


@pytest.mark.parametrize("value", ["{}", bytearray(b"{}"), memoryview(b"{}"), None])
@pytest.mark.parametrize(
    "call",
    [
        sil.validate_document,
        sil.compile_definition,
        lambda value: sil.compile_document(value, lambda chunk: None),
    ],
)
def test_only_immutable_bytes_are_accepted(call, value):
    # The GIL is released while reading, so another thread could change a bytearray underneath it.
    with pytest.raises(TypeError):
        call(value)


def test_results_cannot_be_changed_by_a_caller():
    compiled = sil.compile_definition(json.dumps(DEFINITION).encode())

    with pytest.raises(AttributeError):
        compiled.content_digest = "sha256:0"
    compiled.output_paths.append("/changed")
    assert "/changed" not in compiled.output_paths


def test_other_threads_run_while_a_document_compiles():
    # Holding the GIL through this would stop the spinner, whatever the switch interval is.
    data = _document(*[_observation(f"o{index}") for index in range(5000)])
    stop = threading.Event()
    ticks = [0]

    def spin() -> None:
        while not stop.is_set():
            ticks[0] += 1

    spinner = threading.Thread(target=spin, daemon=True)
    spinner.start()
    try:
        before = ticks[0]
        assert sil.validate_document(data) == 5000
        during = ticks[0] - before
    finally:
        stop.set()
        spinner.join()

    assert during > 1000


def test_holds_the_depth_limits_on_a_small_thread_stack():
    # sil-core recurses as deep as the document nests, and overflowing a stack would abort the
    # process, so its bound has to hold on the smallest stack a server is likely to give a thread.
    def nested(count: int) -> bytes:
        inner = '{"present":{"path":"result[\'a\']"}}'
        when = '{"not":' * count + inner + "}" * count
        return (
            '{"target":{"module":"m","symbol":"f"},"at":{"event":"return"},"when":'
            + when
            + ',"emit":{"event":{"name":"e"}}}'
        ).encode()

    outcomes: dict[str, object] = {}

    def run() -> None:
        outcomes["deep"] = _refusal(sil.compile_definition, b"[" * 200_000).diagnostics[0].code
        # 15 nots around one test is the deepest condition sil-core accepts.
        accepted = sil.compile_definition(nested(15))
        outcomes["accepted"] = accepted.new_artifact().content_digest.startswith("sha256:")
        # 50 still parses and passes the schema, so every stage walks it before it's refused.
        outcomes["expression"] = _refusal(sil.compile_definition, nested(50)).diagnostics[0].code
        outcomes["limit"] = _refusal(sil.compile_definition, nested(70)).diagnostics[0].code

    previous = threading.stack_size(512 * 1024)
    try:
        thread = threading.Thread(target=run)
        thread.start()
        thread.join()
    finally:
        threading.stack_size(previous)

    assert outcomes == {
        "deep": "nesting_too_deep",
        "accepted": True,
        "expression": "expression_depth_limit",
        "limit": "nesting_too_deep",
    }


@pytest.mark.parametrize("path", VALID, ids=lambda path: path.stem)
def test_stored_artifacts_pass_current_policy_without_changing_their_identity(path):
    index = sil.configuration_index()

    def check(chunk):
        for observation in chunk:
            versions = [sil.prepare_definition(version.definition.new_artifact().artifact_json.encode()) for version in observation.versions]
            index.check_observation(observation.id, observation.enabled, versions)

    sil.compile_document(path.read_bytes(), check)


def test_publication_signatures_keep_arbitrary_capture_names_and_numeric_types():
    authored = {**DEFINITION, "capture": {
        "root": {"read": {"literal": -0.0}, "type": "float"},
        "steps": {"read": {"literal": 1}, "type": "int"},
    }}
    compiled = sil.compile_definition(json.dumps(authored).encode()).new_artifact()
    prepared = sil.prepare_definition(compiled.artifact_json.encode())
    sil.configuration_index().check_observation("one", True, [prepared])
    for altered in (compiled.artifact_json.replace('"literal":-0.0', '"literal":0.0'),
                    compiled.artifact_json.replace('"literal":1', '"literal":1.0')):
        with pytest.raises(sil.SilRefused):
            sil.prepare_definition(altered.encode())
    with pytest.raises(TypeError):
        sil.prepare_definition(bytearray(compiled.artifact_json.encode()))
    with pytest.raises(ValueError):
        sil.configuration_index().check_observation("too-many", True, [prepared] * 5)
