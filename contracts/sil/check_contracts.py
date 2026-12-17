"""Check the shared SIL contract fixtures are valid and consistent with each other.

This checks fixtures, not an implementation. Semantic rejections and version selection
are enforced by tests in sil-core and the native runtime, which read the same files.
"""

import gzip
import hashlib
import json
import math
import re
import struct
import sys
from datetime import datetime
from pathlib import Path

from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parent
CORE_CONTRACTS = ROOT
RESERVED = re.compile(r"^(struct|otel)\.")
ATTRIBUTE_NAME = re.compile(r"^[a-z0-9_]+(\.[a-z0-9_]+)*$")
STRUCT_PREFIXES = ("struct.capture.", "struct.observations.")
RETIRED_NAMES = {"struct.capture.event_id", "struct.sdk.dynamic.records"}
SPAN_KIND = {"internal": 1, "server": 2, "client": 3, "producer": 4, "consumer": 5}
SEVERITY_NUMBER = {"trace": 1, "debug": 5, "info": 9, "warn": 13, "error": 17, "fatal": 21}
FAILURES: list[str] = []
# Per-definition limits, as documented in crates/sil-core/README.md.
LIMITS = {"read_inputs": 8, "condition_operations": 32, "expression_depth": 16, "rules": 32, "outputs": 8, "links": 4}
STANDARD_NAMESPACES_FILE = ROOT / "schema/standard-namespaces.txt"


class Invalid(Exception):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        FAILURES.append(message)


def strict_load(text: str):
    """Parse JSON, refusing duplicate keys and NaN or Infinity."""

    def pairs(items):
        result = {}
        for key, value in items:
            if key in result:
                raise Invalid("duplicate_key")
            result[key] = value
        return result

    def bad_number(_value):
        raise Invalid("non_json_number")

    def finite(value):
        number = float(value)
        if math.isinf(number):
            raise Invalid("non_json_number")
        return number

    def bounded(value):
        number = int(value)
        if not -(2**63) <= number < 2**63:
            raise Invalid("non_json_number")
        return number

    return json.loads(text, object_pairs_hook=pairs, parse_constant=bad_number, parse_float=finite, parse_int=bounded)


def load(path: Path):
    return strict_load(path.read_text())


def walk(value):
    yield value
    if isinstance(value, dict):
        for item in value.values():
            yield from walk(item)
    elif isinstance(value, list):
        for item in value:
            yield from walk(item)


def authored_names(definition):
    """Yield names an author controls: span, event, metric and attribute names."""
    for node in walk(definition):
        if not isinstance(node, dict):
            continue
        for key in ("event", "span", "span_update"):
            output = node.get(key)
            if isinstance(output, dict) and isinstance(output.get("name"), str):
                yield output["name"]
        for metric in node.get("metrics", []) if isinstance(node.get("metrics"), list) else []:
            yield metric["name"]
        attributes = node.get("attributes")
        if isinstance(attributes, dict):
            yield from attributes


def standard_namespaces() -> set[str]:
    lines = [line for line in STANDARD_NAMESPACES_FILE.read_text().splitlines() if not line.startswith("#")]
    require(lines == sorted(set(lines)), "standard-namespaces.txt: not sorted and unique")
    for line in lines:
        require(re.fullmatch(r"[a-z0-9_]+", line) is not None, f"standard-namespaces.txt: {line!r}")
        require(line not in {"struct", "otel"}, f"standard-namespaces.txt: {line} is refused, not warned on")
    return set(lines)


def pointer(*parts) -> str:
    return "".join("/" + str(part).replace("~", "~0").replace("/", "~1") for part in parts)


def named_outputs(definition):
    """Yield (pointer, name) for each authored name written out: output and link names and attributes."""
    emits = [(("emit",), definition.get("emit"))]
    emits += [(("on", index, "emit"), rule.get("emit")) for index, rule in enumerate(definition.get("on", []))]
    for prefix, emit in emits:
        emit = emit or {}
        holders = []
        for kind in ("event", "span", "span_update"):
            if kind in emit:
                holders.append(((*prefix, kind), emit[kind]))
                holders += [((*prefix, kind, "links", i), link) for i, link in enumerate(emit[kind].get("links", []))]
        holders += [((*prefix, "metrics", i), metric) for i, metric in enumerate(emit.get("metrics", []))]
        for where, holder in holders:
            if isinstance(holder.get("name"), str):
                yield pointer(*where, "name"), holder["name"]
            for key in holder.get("attributes", {}):
                yield pointer(*where, "attributes", key), key


def triggers(definition):
    """Each place a definition does work, with the outputs it emits there."""
    if "start" in definition:
        yield definition["start"], definition.get("emit")
    else:
        yield definition, definition.get("emit")
    for rule in definition.get("on", []):
        yield rule, rule.get("emit")


def condition_cost(condition) -> int:
    total = 0
    for operator, argument in condition.items():
        if operator == "not":
            total += 1 + condition_cost(argument)
        elif operator in ("and", "or"):
            total += 1 + sum(condition_cost(inner) for inner in argument)
        else:
            total += 1
    return total


def condition_depth(condition) -> int:
    depth = 0
    for operator, argument in condition.items():
        if operator == "not":
            depth = max(depth, 1 + condition_depth(argument))
        elif operator in ("and", "or"):
            depth = max(depth, 1 + max((condition_depth(inner) for inner in argument), default=0))
        else:
            depth = max(depth, 1)
    return depth


def read_cost(read) -> int:
    if not isinstance(read, dict) or "if" not in read:
        return 0
    return condition_cost(read["if"]) + 1 + max(read_cost(read.get("then")), read_cost(read.get("else")))


def read_depth(read) -> int:
    if not isinstance(read, dict) or "if" not in read:
        return 0
    return 1 + max(condition_depth(read["if"]), read_depth(read.get("then")), read_depth(read.get("else")))


def condition_paths(condition):
    for operator, argument in condition.items():
        if operator == "not":
            yield from condition_paths(argument)
        elif operator in ("and", "or"):
            for inner in argument:
                yield from condition_paths(inner)
        elif operator in ("present", "is_null") and isinstance(argument, dict) and "path" in argument:
            yield argument["path"]


def read_paths(read):
    if isinstance(read, str):
        yield read
    elif isinstance(read, dict) and "if" in read:
        yield from condition_paths(read["if"])
        for branch in ("then", "else"):
            if branch in read:
                yield from read_paths(read[branch])


def read_steps(path: str) -> tuple:
    """A read as its root and steps, so args['x'] and args["x"] are one read."""
    root = re.match(r"[A-Za-z_][A-Za-z0-9_]*", path)
    position = root.end() if root else 0
    steps = []
    step = re.compile(r"\['([^']*)'\]|\[\"([^\"]*)\"\]|\.([A-Za-z_][A-Za-z0-9_]*)")
    while position < len(path):
        found = step.match(path, position)
        if not found:
            return (path,)
        single, double, stored = found.groups()
        steps.append(("stored", stored) if stored is not None else ("key", single if single is not None else double))
        position = found.end()
    return (root.group() if root else "", *steps)


def limit_codes(definition) -> set[str]:
    """The per-definition limits a definition breaks, as codes."""
    codes = set()
    if len(definition.get("on", [])) > LIMITS["rules"]:
        # sil-core stops counting there, rather than allocate for every rule.
        return {"rule_limit"}
    reads, operations = set(), {}
    # A rule at plain `after`, in an operation tracked from `before` an await, runs at that await's `after`.
    start_at = definition.get("start", {}).get("at", {})
    tracked_after = {"event": "after", "operation": start_at["operation"]} if start_at.get("event") == "before" else None
    for holder, emit in triggers(definition):
        at = holder.get("at")
        point = json.dumps(tracked_after if tracked_after and at == {"event": "after"} else at, sort_keys=True)
        conditions = [holder["when"]] if "when" in holder else []
        conditions += [m["when"] for m in (emit or {}).get("metrics", []) if "when" in m]
        captures = [capture["read"] for capture in holder.get("capture", {}).values()]
        depths = [condition_depth(c) for c in conditions] + [read_depth(r) for r in captures]
        if any(depth > LIMITS["expression_depth"] for depth in depths):
            codes.add("expression_depth_limit")
        cost = sum(condition_cost(c) for c in conditions) + sum(read_cost(r) for r in captures)
        operations[point] = operations.get(point, 0) + cost
        paths = [p for c in conditions for p in condition_paths(c)] + [p for r in captures for p in read_paths(r)]
        for path in paths:
            read = read_steps(path)
            if read[0] not in ("start", "duration_s", "duration_ns"):
                reads.add((point, read))
        emit = emit or {}
        outputs = sum(kind in emit for kind in ("event", "span", "span_update")) + len(emit.get("metrics", []))
        if outputs > LIMITS["outputs"]:
            codes.add("output_limit")
        if any(len(emit.get(kind, {}).get("links", [])) > LIMITS["links"] for kind in ("span", "span_update")):
            codes.add("link_limit")
    if len(reads) > LIMITS["read_inputs"]:
        codes.add("read_input_limit")
    if any(total > LIMITS["condition_operations"] for total in operations.values()):
        codes.add("condition_operation_limit")
    return codes


def metric_conflicts(doc) -> list[tuple[str, str]]:
    """Each metric whose instrument, or else unit, differs from the first with its name: in one
    definition whatever the observation's state, and across enabled observations and versions."""
    seen: dict[str, tuple[str, str]] = {}
    conflicts = []

    def compare(first: dict, metric: dict) -> None:
        shape = first.setdefault(metric["name"], (metric["type"], metric["unit"]))
        if shape[0] != metric["type"]:
            conflicts.append((metric["name"], "type"))
        elif shape[1] != metric["unit"]:
            conflicts.append((metric["name"], "unit"))

    for observation in doc["observations"]:
        enabled = observation.get("enabled") is not False
        for position, version in enumerate(observation["versions"]):
            own: dict[str, tuple[str, str]] = {}
            for _, emit in triggers(version["definition"]):
                for metric in (emit or {}).get("metrics", []):
                    first_here = metric["name"] not in own
                    compare(own, metric)
                    # Versions past the limit of four are refused already, so they aren't compared.
                    if enabled and position < 4 and first_here:
                        compare(seen, metric)
    return conflicts


def definitions_of(doc):
    for observation in doc["observations"]:
        for version in observation["versions"]:
            yield version["definition"]


def valid_examples() -> list[Path]:
    return sorted(
        path
        for directory in ("valid", "compiler-only")
        for path in (ROOT / "examples" / directory).glob("*.json")
    )


def check_examples(validator) -> None:
    valid = valid_examples()
    require(bool(valid), "no valid examples")
    for path in [*valid, ROOT / "examples/ruby/ruby-collection-counts.json"]:
        doc = load(path)
        for error in validator.iter_errors(doc):
            FAILURES.append(f"{path.name}: {error.message}")
        for definition in definitions_of(doc):
            for name in authored_names(definition):
                require(not RESERVED.match(name), f"{path.name}: reserved authored name {name}")
            for node in walk(definition):
                if isinstance(node, dict) and isinstance(node.get("span_update"), dict):
                    require("events" not in node["span_update"], f"{path.name}: span_update.events (R32)")
        for definition in definitions_of(doc):
            broken = limit_codes(definition)
            require(not broken, f"{path.name}: over a per-definition limit: {sorted(broken)}")
        require(not metric_conflicts(doc), f"{path.name}: metric conflict {metric_conflicts(doc)}")
        for observation in doc["observations"]:
            for version in [observation, *observation["versions"]]:
                text = version.get("description")
                if text is not None:
                    require(len(text.encode()) <= 1024, f"{path.name}: description over 1 KiB")

    cases = load(ROOT / "examples/invalid/cases.json")
    listed = {case["file"] for case in cases}
    present = {p.name for p in (ROOT / "examples/invalid").glob("*.json")} - {"cases.json"}
    require(listed == present, f"invalid cases and files differ: {sorted(listed ^ present)}")
    for case in cases:
        path = ROOT / "examples/invalid" / case["file"]
        try:
            doc = load(path)
        except Invalid as exc:
            require(case["stage"] == "parse", f"{path.name}: unexpected parse failure {exc}")
            require(case["code"] == str(exc), f"{path.name}: expected {case['code']}, got {exc}")
            continue
        require(case["stage"] != "parse", f"{path.name}: parsed but expected {case['code']}")
        rejected = any(True for _ in validator.iter_errors(doc))
        if case["stage"] == "schema":
            require(rejected, f"{path.name}: schema accepted a schema-stage case")
        else:
            # Passing the schema is what makes this a semantic case; sil-core rejects it.
            require(not rejected, f"{path.name}: schema rejected a semantic-stage case")
        if case["code"] == "reserved_name":
            names = [name for definition in definitions_of(doc) for name in authored_names(definition)]
            require(any(RESERVED.match(name) for name in names), f"{path.name}: no reserved authored name")
        limits = {"rule_limit", "output_limit", "link_limit", "expression_depth_limit", "condition_operation_limit", "read_input_limit"}
        if case["code"] in limits:
            broken = set().union(*(limit_codes(definition) for definition in definitions_of(doc)))
            require(broken == {case["code"]}, f"{path.name}: breaks {sorted(broken)}, not only {case['code']}")
        if case["code"] == "metric_conflict":
            differs = {field for _, field in metric_conflicts(doc)}
            wanted = {"metric_unit_conflict.json": {"unit"}, "metric_instrument_conflict.json": {"type"}}
            require(differs == wanted.get(path.name, differs) and bool(differs), f"{path.name}: metric conflicts {differs}")
        if case["code"] == "description_too_long":
            texts = [v.get("description", "") for o in doc["observations"] for v in [o, *o["versions"]]]
            require(any(len(text.encode()) > 1024 for text in texts), f"{path.name}: no description over 1 KiB")


def check_warnings() -> None:
    """examples/warnings.json lists every standard_name warning the valid examples give, and no more."""
    namespaces = standard_namespaces()
    expected = []
    for path in valid_examples():
        for index, observation in enumerate(load(path)["observations"]):
            for position, version in enumerate(observation["versions"]):
                prefix = pointer("observations", index, "versions", position, "definition")
                for where, name in named_outputs(version["definition"]):
                    if "." in name and name.split(".")[0] in namespaces:
                        expected.append({"file": path.name, "code": "standard_name", "path": prefix + where})
    listed = load(ROOT / "examples/warnings.json")
    key = lambda warning: (warning["file"], warning["path"])  # noqa: E731
    require(sorted(listed, key=key) == sorted(expected, key=key), "examples/warnings.json differs from the valid examples")


def canonical(value) -> bytes:
    """Encode a normalized value in the typed, length-framed form the digest covers."""

    def frame(tag: bytes, body: bytes) -> bytes:
        return tag + len(body).to_bytes(8, "big") + body

    if value is None:
        return frame(b"N", b"")
    if value is True:
        return frame(b"T", b"")
    if value is False:
        return frame(b"F", b"")
    if isinstance(value, int):
        return frame(b"I", str(value).encode("ascii"))
    if isinstance(value, float):
        return frame(b"D", struct.pack(">d", value))
    if isinstance(value, str):
        return frame(b"S", value.encode("utf-8"))
    if isinstance(value, list):
        return frame(b"L", b"".join(canonical(item) for item in value))
    return frame(b"M", b"".join(canonical(key) + canonical(value[key]) for key in sorted(value)))


def check_identity() -> dict[str, dict]:
    """Check each vector's digest, including the historical Ruby definition we now refuse.

    A vector's source is its document's runtime and its definition: the runtime is part of the
    normalized form, so the same definition for two runtimes has two identities."""
    vectors = load(ROOT / "identity/identity-vectors.json")
    expected = {}
    runtimes = {}
    for path in valid_examples():
        document = load(path)
        for observation in document["observations"]:
            for index, version in enumerate(observation["versions"]):
                name = f"{path.stem}/{observation['id']}/{index}"
                expected[name] = version["definition"]
                runtimes[name] = document["runtime"]
    legacy = load(ROOT / "examples/invalid/ruby_unwind.json")
    legacy_name = "ruby-boundary-events/checkout.failed/0"
    (expected[legacy_name],) = definitions_of(legacy)
    runtimes[legacy_name] = legacy["runtime"]
    # Vectors are per distinct definition, so examples that repeat a definition share one.
    sources = {canonical([vector["runtime"], vector["definition"]]) for vector in vectors}
    for name, definition in expected.items():
        require(canonical([runtimes[name], definition]) in sources, f"{name}: valid example has no identity vector")
    for vector in vectors:
        require(vector["name"] in expected, f"{vector['name']}: identity vector has no corresponding example")
    # Two spellings can share a digest: a written default normalizes the same as an omitted one.
    require(len(sources) == len(vectors), "identity vectors repeat a definition")
    digests: dict[str, dict] = {}
    for vector in vectors:
        digest = vector["content_digest"]
        digests[digest] = vector
        if vector["name"] in expected:
            require(canonical(vector["definition"]) == canonical(expected[vector["name"]]), f"{vector['name']}: differs from its example")
            require(vector["runtime"] == runtimes[vector["name"]], f"{vector['name']}: runtime differs from its example")
        require(vector["normalized"]["normalization"] == "sil-normalized/1", f"{vector['name']}: normalization")
        require(vector["normalized"]["language_version"] == "0.1.0", f"{vector['name']}: language version")
        require(vector["normalized"]["runtime"] == vector["runtime"], f"{vector['name']}: normalized runtime")
        encoded = canonical(vector["normalized"])
        require("sha256:" + hashlib.sha256(encoded).hexdigest() == digest, f"{vector['name']}: digest")
        if "canonical_hex" in vector:
            require(vector["canonical_hex"] == encoded.hex(), f"{vector['name']}: canonical bytes")
    return digests


def action_at(definition: dict, path: str):
    """Follow an action path such as /on/0/emit/event, or return None if it leads nowhere."""
    node = definition
    for step in path.strip("/").split("/"):
        key = int(step) if step.isdigit() else step
        try:
            node = node[key]
        except (KeyError, IndexError, TypeError):
            return None
    return node


def read_roots(value) -> set[str]:
    """Collect path roots from a normalized read or condition, including predicates."""
    return {node["root"] for node in walk(value) if isinstance(node, dict) and "root" in node}


def expected_requirements(definition: dict, runtime: str) -> dict:
    """Derive what an artifact must declare from its normalized definition and its runtime."""
    points, roots = set(definition.get("end", {}).get("events", [])), set()
    for phase in [definition, definition.get("start", {}), *definition.get("on", [])]:
        if "at" in phase:
            points.add(phase["at"]["event"])
        roots |= read_roots(phase.get("when"))
        for capture in phase.get("capture", {}).values():
            roots |= read_roots(capture["read"])
    return {"runtime": runtime, "points": sorted(points), "read_roots": sorted(roots)}


def expected_output_paths(definition: dict) -> list[str]:
    paths = []
    for prefix, emit in [("/emit", definition.get("emit"))] + [
        (f"/on/{index}/emit", rule.get("emit")) for index, rule in enumerate(definition.get("on", []))
    ]:
        emit = emit or {}
        paths += [f"{prefix}/{kind}" for kind in ("event", "span", "span_update") if kind in emit]
        paths += [f"{prefix}/metrics/{index}" for index in range(len(emit.get("metrics", [])))]
    return sorted(paths)


def check_artifact(artifact: dict, digests: dict[str, dict], where: str) -> None:
    require(artifact["artifact_format"] == "sil-definition/1", f"{where}: artifact format")
    vector = digests.get(artifact["content_digest"])
    require(vector is not None, f"{where}: digest has no identity vector")
    if vector is not None:
        same = canonical(artifact["definition"]) == canonical(vector["normalized"]["definition"])
        require(same, f"{where}: definition differs from its identity vector")
        normalized = vector["normalized"]
        require(artifact["language_version"] == normalized["language_version"], f"{where}: language version")
        require(artifact["normalization_version"] == normalized["normalization"], f"{where}: normalization version")
        require(artifact["requirements"]["runtime"] == normalized["runtime"], f"{where}: runtime differs from its identity vector")
    runtime = artifact["requirements"]["runtime"]
    require(artifact["requirements"] == expected_requirements(artifact["definition"], runtime), f"{where}: requirements")
    declared = sorted(output["action_path"] for output in artifact["outputs"])
    require(declared == expected_output_paths(artifact["definition"]), f"{where}: outputs differ from the definition")
    require(re.fullmatch(r"def_[0-9a-f]{32}", artifact["definition_id"]) is not None, f"{where}: definition ID")
    for output in artifact["outputs"]:
        require(re.fullmatch(r"out_[0-9a-f]{32}", output["output_id"]) is not None, f"{where}: output ID")
        require(action_at(artifact["definition"], output["action_path"]) is not None, f"{where}: action path {output['action_path']}")
    require("description" not in artifact["definition"], f"{where}: description in definition (R37)")


def check_applied(folder: str, definitions: dict, observations: dict) -> None:
    """After applying a package: nothing is orphaned, and no two observations span one target."""
    used = {m["definitionId"] for record in observations.values() for m in record["memberships"]}
    require(used <= set(definitions), f"{folder}: membership of a removed definition")
    require(set(definitions) <= used, f"{folder}: definition no membership uses")
    span_targets: dict[tuple, str] = {}
    for identifier, record in observations.items():
        for membership in record["memberships"]:
            definition = definitions.get(membership["definitionId"], {}).get("definition", {})
            if "span" not in definition.get("emit", {}):
                continue
            target = (definition["target"]["module"], definition["target"]["symbol"])
            require(span_targets.setdefault(target, identifier) == identifier, f"{folder}: span conflict on {target}")


def check_config(digests: dict[str, dict]) -> dict[int, dict]:
    """Check both packages, and return what each published revision contains."""
    states: dict[int, dict] = {}
    previous = None
    for folder, kind in (("full", "full"), ("changes", "changes")):
        base = ROOT / "config" / folder
        descriptor = load(base / "descriptor.json")
        compressed = (base / "payload.jsonl.gz").read_bytes()
        decoded = (base / "payload.jsonl").read_bytes()
        require(gzip.decompress(compressed) == decoded, f"{folder}: payload.jsonl.gz differs from payload.jsonl")
        require(descriptor["format"] == "struct-config/1", f"{folder}: format")
        require(descriptor["kind"] == kind, f"{folder}: kind")
        require(descriptor["compressedBytes"] == len(compressed), f"{folder}: compressedBytes")
        require(descriptor["decodedBytes"] == len(decoded), f"{folder}: decodedBytes")
        require(descriptor["payloadSha256"] == hashlib.sha256(compressed).hexdigest(), f"{folder}: payloadSha256")
        require(descriptor["head"]["revision"] >= descriptor["result"]["revision"], f"{folder}: head behind result")
        require((descriptor["base"] is None) == (kind == "full"), f"{folder}: base")
        if kind == "changes":
            require(descriptor["base"] == previous["result"], f"{folder}: base is not the full package's result")
        records = [strict_load(line) for line in decoded.decode().splitlines()]
        state = states[previous["result"]["revision"]] if kind == "changes" else {"definitions": {}, "observations": {}}
        available = dict(state["definitions"])
        observations = dict(state["observations"])
        overlays = set()
        for record in records:
            if record["kind"] == "definition":
                check_artifact(record["artifact"], digests, folder)
                available[record["artifact"]["definition_id"]] = record["artifact"]
            elif record["kind"] == "overlay":
                overlays.add(record["overlayId"])
            elif record["kind"] == "removal" and record["recordKind"] == "observation":
                require(record["observationId"] in observations, f"{folder}: removal of unknown observation")
                observations.pop(record["observationId"], None)
            elif record["kind"] == "removal":
                require(record["recordKind"] == "definition", f"{folder}: removal kind")
                require(record["definitionId"] in available, f"{folder}: removal of unknown definition")
                available.pop(record["definitionId"], None)
            elif record["kind"] == "observation":
                observations[record["observationId"]] = record
        for record in records:
            if record["kind"] != "observation":
                continue
            require("description" not in record, f"{folder}: description in snapshot (R37)")
            require(len(record["memberships"]) <= 4, f"{folder}: more than four offers")
            tokens = [m["token"] for m in record["memberships"]]
            require(len(tokens) == len(set(tokens)), f"{folder}: duplicate membership token")
            for membership in record["memberships"]:
                require("description" not in membership, f"{folder}: description in membership (R37)")
                require(membership["definitionId"] in available, f"{folder}: unknown definition")
                owner = membership["owner"]
                require(owner["kind"] in {"baseline", "overlay"}, f"{folder}: owner kind")
                if owner["kind"] == "overlay":
                    require(owner["overlayId"] in overlays, f"{folder}: unknown overlay")
        check_applied(folder, available, observations)
        states[descriptor["result"]["revision"]] = {"definitions": available, "observations": observations}
        previous = descriptor
    return states


def attributes_of(document) -> list[list[dict]]:
    return [node["attributes"] for node in walk(document) if isinstance(node, dict) and isinstance(node.get("attributes"), list)]


def attribute_map(items: list[dict]) -> dict:
    return {item["key"]: next(iter(item["value"].values())) for item in items}


def check_names(path: Path, document) -> None:
    for items in attributes_of(document):
        for item in items:
            key = item["key"]
            require(ATTRIBUTE_NAME.match(key) is not None, f"{path.name}: attribute casing {key} (R36)")
            require(key not in RETIRED_NAMES, f"{path.name}: retired name {key}")
            if key.startswith("struct."):
                require(key.startswith(STRUCT_PREFIXES), f"{path.name}: unexpected Struct prefix {key} (R36)")


def records_in(document, field: str) -> list[dict]:
    return [node[field] for node in walk(document) if isinstance(node, dict) and field in node]


def resolve_refs(path: Path, references: list[dict], states: dict[int, dict], kinds: set[str]) -> list[tuple[str, dict, str]]:
    """Follow each ref to its published definition and output; return (output kind, action, target)."""
    actions = []
    for ref in references:
        where = f"{path.name}: ref {ref['output_id']}"
        state = states.get(ref["publication_revision"])
        require(state is not None, f"{where}: unknown publication revision")
        observation = state["observations"].get(ref["observation_id"]) if state else None
        require(observation is not None, f"{where}: observation not published at this revision")
        if observation is None:
            continue
        owner = {"kind": ref["owner"]["kind"]}
        if "overlay_id" in ref["owner"]:
            owner["overlayId"] = ref["owner"]["overlay_id"]
        fits = any(m["definitionId"] == ref["definition_id"] and m["owner"] == owner for m in observation["memberships"])
        require(fits, f"{where}: no membership with this definition and owner")
        artifact = state["definitions"].get(ref["definition_id"])
        require(artifact is not None, f"{where}: unknown definition")
        outputs = {o["output_id"]: o["action_path"] for o in artifact["outputs"]} if artifact else {}
        require(ref["output_id"] in outputs, f"{where}: output not on this definition")
        if ref["output_id"] in outputs:
            action_path = outputs[ref["output_id"]]
            kind = action_path.rsplit("/", 1)[1]
            require(kind in kinds, f"{where}: {kind} output on a record that takes {sorted(kinds)}")
            target = artifact["definition"]["target"]
            actions.append((kind, action_at(artifact["definition"], action_path), f"{target['module']}.{target['symbol']}"))
    return actions


def check_attributes(path: Path, values: dict, actions: list[tuple[str, dict, str]]) -> None:
    """Every authored attribute is on the record or explains its absence; nothing else is added."""
    authored = {key for _, action, _ in actions for key in action.get("attributes", {})}
    states = json.loads(values.get("struct.capture.field_states", "{}"))
    for key in states:
        require(key in authored, f"{path.name}: field state for unauthored {key}")
        require(key not in values, f"{path.name}: field state for present {key}")
    for key in authored:
        require(key in values or key in states, f"{path.name}: authored {key} is neither present nor explained")
    extra = {k for k in values if k not in authored and k != "log.record.uid" and not k.startswith(("code.", "struct.capture."))}
    require(not extra, f"{path.name}: attributes no output authored: {sorted(extra)}")


def check_code_location(path: Path, values: dict) -> None:
    for key in ("code.function.name", "code.file.path", "code.line.number"):
        require(key in values, f"{path.name}: {key} (R34)")


def check_resources(path: Path, document, scope: dict) -> None:
    resources = [node["resource"] for node in walk(document) if isinstance(node, dict) and "resource" in node]
    require(bool(resources), f"{path.name}: no resource")
    for resource in resources:
        values = attribute_map(resource["attributes"])
        require(values.get("service.name") == scope["service"], f"{path.name}: service.name differs from the config scope")
        environment = values.get("deployment.environment.name")
        require(environment == scope["environment"], f"{path.name}: deployment.environment.name (R33)")


def check_expiry(path: Path, span: dict, references: list[dict], overlays: dict[str, str]) -> None:
    """A span cut short by expiry started before its overlay's deadline and ended at or after it."""
    expired = [ref["owner"]["overlay_id"] for ref in references if ref.get("completion_reason") == "expired"]
    require(bool(expired), f"{path.name}: expired span with no overlay contributor")
    for overlay in expired:
        moment = datetime.fromisoformat(overlays[overlay])
        deadline = int(moment.timestamp()) * 1_000_000_000
        require(int(span["startTimeUnixNano"]) < deadline, f"{path.name}: span started after its overlay expired")
        require(int(span["endTimeUnixNano"]) >= deadline, f"{path.name}: span ended before its overlay expired")


def check_records(states: dict[int, dict], scope: dict, overlays: dict[str, str]) -> None:
    metric_names = {
        metric["name"]
        for state in states.values()
        for artifact in state["definitions"].values()
        for node in walk(artifact["definition"])
        if isinstance(node, dict) and isinstance(node.get("metrics"), list)
        for metric in node["metrics"]
    }
    for path in sorted((ROOT / "record").glob("*.otlp.json")):
        document = load(path)
        check_names(path, document)
        check_resources(path, document, scope)
        for instrumentation in [n["scope"] for n in walk(document) if isinstance(n, dict) and "scope" in n]:
            require(instrumentation["name"] == "struct.capture", f"{path.name}: instrumentation scope (R36)")
        for batch in records_in(document, "logRecords"):
            for record in batch:
                values = attribute_map(record["attributes"])
                require("log.record.uid" in values, f"{path.name}: log.record.uid (R31)")
                require(values.get("struct.capture.metadata_version") == "1", f"{path.name}: metadata version")
                require("eventName" in record, f"{path.name}: eventName")
                check_code_location(path, values)
                actions = resolve_refs(path, json.loads(values["struct.capture.refs"]), states, {"event"})
                require(len(actions) == 1, f"{path.name}: an event has one output")
                for _, action, target in actions:
                    require(values["code.function.name"] == target, f"{path.name}: code.function.name differs from target")
                    require(action["name"] == record["eventName"], f"{path.name}: event name differs from its output")
                    severity = SEVERITY_NUMBER[action.get("severity", "info")]
                    require(record["severityNumber"] == severity, f"{path.name}: severityNumber differs from its output")
                check_attributes(path, values, actions)
        for batch in records_in(document, "spans"):
            for span in batch:
                require("events" not in span, f"{path.name}: span events (R32)")
                values = attribute_map(span["attributes"])
                check_code_location(path, values)
                actions = resolve_refs(path, json.loads(values["struct.capture.refs"]), states, {"span", "span_update"})
                creators = [(action, target) for kind, action, target in actions if kind == "span"]
                require(len(creators) == 1, f"{path.name}: a span has one creating output")
                for creator, target in creators:
                    require(creator["name"] == span["name"], f"{path.name}: span name differs from its creator")
                    require(span["kind"] == SPAN_KIND[creator["kind"]], f"{path.name}: span kind differs from its creator")
                    require(values["code.function.name"] == target, f"{path.name}: code.function.name differs from target")
                require(values.get("struct.capture.metadata_version") == "1", f"{path.name}: metadata version")
                authored_status = any("status" in action for _, action, _ in actions)
                require(bool(span["status"]) == authored_status, f"{path.name}: span status not from an authored output")
                check_attributes(path, values, actions)
                completion = values.get("struct.capture.completion")
                require(completion in {"complete", "incomplete"}, f"{path.name}: completion")
                references = json.loads(values["struct.capture.refs"])
                contributors = [ref["completion"] for ref in references]
                expected = "incomplete" if "incomplete" in contributors else "complete"
                require(completion == expected, f"{path.name}: span completion must follow contributors (R15)")
                reason = values.get("struct.capture.completion_reason")
                if completion == "incomplete":
                    require(reason in {"stopped", "expired", "shutdown"}, f"{path.name}: completion reason")
                    reasons = {ref.get("completion_reason") for ref in references}
                    require(reason in reasons, f"{path.name}: completion reason from no contributor")
                    if reason == "expired":
                        check_expiry(path, span, references, overlays)
                else:
                    require(reason is None, f"{path.name}: reason on a complete span")
        for metric in [m for batch in records_in(document, "metrics") for m in batch]:
            require(metric["name"] in metric_names, f"{path.name}: metric {metric['name']} has no published output")
        for point_set in records_in(document, "dataPoints"):
            for point in point_set:
                for item in point["attributes"]:
                    key = item["key"]
                    require(not key.startswith(("struct.", "code.")), f"{path.name}: {key} on a metric (R29, R34)")


# Each health field's OTLP value wrapper: the codec's built-ins carry strings and signed 64-bit
# integers, which OTLP/JSON writes as decimal strings.
HEALTH_INTEGERS = {"struct.observations.process_sequence", "struct.observations.overflow_count"}


def health_value_problems(record: dict) -> list[str]:
    """What is wrong with a health record's attribute value types, if anything."""
    problems = []
    for item in record["attributes"]:
        key, value = item["key"], item["value"]
        if key in HEALTH_INTEGERS:
            number = value.get("intValue") if set(value) == {"intValue"} else None
            if not (isinstance(number, str) and re.fullmatch(r"-?[0-9]+", number)
                    and -(2**63) <= int(number) < 2**63):
                problems.append(f"health: {key} is a signed 64-bit intValue")
        elif set(value) != {"stringValue"} or not isinstance(value["stringValue"], str):
            problems.append(f"health: {key} is a stringValue")
    return problems


def check_health(scope: dict) -> None:
    mapping = load(ROOT / "health/reason-mapping.json")
    reasons = set(mapping["health_reasons"])
    for code, reason in mapping["bind_code_to_reason"].items():
        require(reason in reasons, f"reason mapping: {code} maps to unknown {reason}")
    for outcome, reason in mapping["prepare_outcome_to_reason"].items():
        require(reason is None or reason in reasons, f"reason mapping: {outcome} maps to unknown {reason}")
    path = ROOT / "health/event.otlp.json"
    document = load(path)
    check_names(path, document)
    check_resources(path, document, scope)
    for instrumentation in [n["scope"] for n in walk(document) if isinstance(n, dict) and "scope" in n]:
        require(instrumentation["name"] == "struct.capture", f"{path.name}: instrumentation scope (R36)")
    # As the consumer rebuilds the SDK's health records, and as the SDK's OTel logs path sends
    # them: the six fields of a condition, or the three of a representative ID, then the stream ID
    # and the event ID, both 32 lowercase hex characters. Nothing else; no scope version.
    condition = ["observation_id", "condition_key", "reason", "code", "process_sequence", "overflow_count"]
    representative = ["condition_key", "process_sequence", "observation_id"]
    for batch in records_in(document, "logRecords"):
        for record in batch:
            values = attribute_map(record["attributes"])
            names = [item["key"] for item in record["attributes"]]
            if record["eventName"] == "struct.observations.health.representative_id":
                fields = representative
                require(record["severityNumber"] == 9, "health: representative ID severity is INFO")
            else:
                require(record["eventName"] == "struct.observations.health", "health: event name")
                fields = condition
                reason = values["struct.observations.reason"]
                require(reason in reasons, "health: reason")
                # A recovery keeps the code it recovers from.
                bound = mapping["bind_code_to_reason"].get(values["struct.observations.code"])
                require(reason == "recovered" or bound is None or bound == reason, "health: code")
                info = reason in {"recovered", "stopped", "expired"}
                require(record["severityNumber"] == (9 if info else 13), "health: severity from the reason")
            require(names == ["struct.observations." + name for name in fields]
                    + ["struct.observations.stream_id", "log.record.uid"],
                    "health: exactly the built-in definition's fields, the stream ID and the event ID")
            for name in ("struct.observations.stream_id", "log.record.uid"):
                require(re.fullmatch(r"[0-9a-f]{32}", values[name]) is not None, f"health: {name} is 32 lowercase hex")
            for problem in health_value_problems(record):
                require(False, problem)
            require(record["severityText"] == ("INFO" if record["severityNumber"] == 9 else "WARN"), "health: severity text")
    for instrumentation in [n["scope"] for n in walk(document) if isinstance(n, dict) and "scope" in n]:
        require(not instrumentation.get("version"), f"{path.name}: health scope has no version")
    # The type check itself refuses a field with the wrong wrapper.
    sample = next(record for batch in records_in(document, "logRecords") for record in batch
                  if record["eventName"] == "struct.observations.health")
    for key, wrong in (("struct.observations.observation_id", {"intValue": "123"}),
                       ("struct.observations.process_sequence", {"stringValue": "1"})):
        broken = json.loads(json.dumps(sample))
        next(item for item in broken["attributes"] if item["key"] == key)["value"] = wrong
        require(health_value_problems(broken) != [], f"health: the type check accepts {key} as {wrong}")


PREVIEW_RECEIPT_FIELDS = {
    "preview_id": "stringValue", "config_revision": "intValue", "state": "stringValue", "reason": "stringValue",
    "code": "stringValue", "covered_from_unix_ms": "intValue", "covered_to_unix_ms": "intValue",
    "matches": "intValue", "hook_calls": "intValue", "unavailable_observations": "intValue",
    "receipt_sequence": "intValue", "final": "boolValue",
}


def receipt_value_problems(record: dict) -> list[str]:
    """What is wrong with a preview receipt's attribute value types, if anything."""
    wrappers = {"struct.observations." + name: wrapper for name, wrapper in PREVIEW_RECEIPT_FIELDS.items()}
    problems = []
    for item in record["attributes"]:
        key, value = item["key"], item["value"]
        wrapper = wrappers.get(key, "stringValue")
        inner = value.get(wrapper) if set(value) == {wrapper} else None
        if wrapper == "intValue":
            ok = isinstance(inner, str) and re.fullmatch(r"-?[0-9]+", inner) is not None and -(2**63) <= int(inner) < 2**63
        elif wrapper == "boolValue":
            ok = isinstance(inner, bool)
        else:
            ok = isinstance(inner, str)
        if not ok:
            problems.append(f"preview receipt: {key} is a {wrapper}")
    return problems


def check_preview_receipt(scope: dict) -> None:
    """Preview coverage receipts as the consumer rebuilds them under the built-in receipt
    definition, and as an SDK's OTel logs path sends them: the twelve fields in order, then the
    stream ID and the event ID. Always INFO."""
    reasons = set(load(ROOT / "health/reason-mapping.json")["health_reasons"])
    path = ROOT / "health/preview-receipt.otlp.json"
    document = load(path)
    check_names(path, document)
    check_resources(path, document, scope)
    for instrumentation in [n["scope"] for n in walk(document) if isinstance(n, dict) and "scope" in n]:
        require(instrumentation["name"] == "struct.capture", f"{path.name}: instrumentation scope (R36)")
        require(not instrumentation.get("version"), f"{path.name}: receipt scope has no version")
    states = set()
    for batch in records_in(document, "logRecords"):
        for record in batch:
            require(record["eventName"] == "struct.observations.preview.receipt", "preview receipt: event name")
            require(record["severityNumber"] == 9 and record["severityText"] == "INFO", "preview receipt: always INFO")
            names = [item["key"] for item in record["attributes"]]
            require(names == ["struct.observations." + name for name in PREVIEW_RECEIPT_FIELDS]
                    + ["struct.observations.stream_id", "log.record.uid"],
                    "preview receipt: exactly the built-in definition's fields, the stream ID and the event ID")
            problems = receipt_value_problems(record)
            for problem in problems:
                require(False, problem)
            if problems:
                continue
            values = attribute_map(record["attributes"])
            for name in ("struct.observations.stream_id", "log.record.uid"):
                require(re.fullmatch(r"[0-9a-f]{32}", values[name]) is not None, f"preview receipt: {name} is 32 lowercase hex")
            state, reason = values["struct.observations.state"], values["struct.observations.reason"]
            states.add(state)
            allowed = {"counting": reasons | {""}, "unavailable": reasons, "removed": {"ended", "shutdown"}}
            require(reason in allowed.get(state, set()), f"preview receipt: reason {reason!r} for state {state!r}")
            if state == "unavailable":
                require(values["struct.observations.matches"] == "0" and values["struct.observations.hook_calls"] == "0",
                        "preview receipt: an unavailable stream counts nothing")
            require(int(values["struct.observations.covered_from_unix_ms"]) <= int(values["struct.observations.covered_to_unix_ms"]),
                    "preview receipt: coverage starts before it ends")
            require(int(values["struct.observations.receipt_sequence"]) >= 1, "preview receipt: sequence starts at 1")
            require(int(record["timeUnixNano"]) == int(values["struct.observations.covered_to_unix_ms"]) * 1_000_000,
                    "preview receipt: the record time is the end of what it covers")
    require(states == {"counting", "unavailable", "removed"}, "preview receipt: one example of each state")
    sample = next(record for batch in records_in(document, "logRecords") for record in batch)
    for key, wrong in (("struct.observations.matches", {"stringValue": "1"}),
                       ("struct.observations.final", {"stringValue": "true"})):
        broken = json.loads(json.dumps(sample))
        next(item for item in broken["attributes"] if item["key"] == key)["value"] = wrong
        require(receipt_value_problems(broken) != [], f"preview receipt: the type check accepts {key} as {wrong}")


def check_selection(validator) -> None:
    mapping = load(ROOT / "health/reason-mapping.json")
    names = set()
    for case in load(ROOT / "selection/cases.json"):
        require(case["name"] not in names, f"duplicate selection case {case['name']}")
        names.add(case["name"])
        selected = case["selected_index"]
        require(selected is None or 0 <= selected < len(case["candidates"]), f"{case['name']}: selected index")
        outcome, code = case["expected_outcome"], case["expected_code"]
        require((selected is not None) == (outcome == "selected"), f"{case['name']}: outcome and index disagree")
        require(outcome in mapping["prepare_outcome_to_reason"], f"{case['name']}: unknown outcome {outcome}")
        if code is not None:
            reason = mapping["bind_code_to_reason"].get(code)
            require(reason == mapping["prepare_outcome_to_reason"].get(outcome), f"{case['name']}: {code} doesn't fit {outcome}")
        require(len(case["candidates"]) <= 4, f"{case['name']}: more than four candidates")
        for candidate in case["candidates"]:
            observation = {"id": "selection.case", "description": "Selection case.", "versions": [{"definition": candidate}]}
            document = {"version": "0.1.0", "runtime": "python", "observations": [observation]}
            for error in validator.iter_errors(document):
                FAILURES.append(f"{case['name']}: {error.message}")


ENCODING_VECTORS = (
    "event-beside-span-update.json", "event-mixed-types.json", "event-one-int.json", "event-paired-rule.json",
    "event-paired-start.json", "event-static-unicode.json",
    "metric-counter.json", "metric-gauge.json", "metric-histogram.json", "metric-up-down-counter.json",
    "span-creator.json", "span-update-field-name.json", "span-update-literal-name.json", "span-update-no-name.json",
)
INSTRUMENTS = {
    "counter": ("delta", True), "up_down_counter": ("cumulative", False),
    "gauge": ("cumulative", False), "histogram": ("delta", False),
}
ENCODING_TYPES = {bool: "bool", int: "int", float: "float", str: "string"}
# The field a span name read from a capture travels in: reserved, first in `fields`, never an attribute.
SPAN_NAME_FIELD = "struct.span.name"
OUTPUT_PATH = re.compile(r"(?:/on/(0|[1-9][0-9]*))?/emit/(event|span|span_update|metrics/(0|[1-9][0-9]*))")


def encoded_attributes(attributes: dict, capture: dict) -> tuple[list, list]:
    """Captured values as typed fields and literals as static values, in the artifact's order."""
    fields, static = [], []
    for key, operand in attributes.items():
        if isinstance(operand, dict):
            fields.append({"name": key, "type": capture[operand["field"]]["type"]})
        else:
            static.append({"name": key, "type": ENCODING_TYPES[type(operand)], "value": operand})
    return fields, static


def output_encoding(artifact: dict, output_id: str, path: str) -> dict:
    """What an output's encoding must be, from its artifact alone. A rule's outputs read the
    start's captures too; a point definition's read its own."""
    definition = artifact["definition"]
    match = OUTPUT_PATH.fullmatch(path)
    require(match is not None, f"{path}: not an encoded output")
    start = definition.get("start", {}).get("capture", {})
    if match.group(1) is None:
        emit, capture = definition["emit"], start if "start" in definition else definition.get("capture", {})
    else:
        rule = definition["on"][int(match.group(1))]
        emit, capture = rule["emit"], {**start, **rule.get("capture", {})}
    kind = match.group(2)
    ids = {"definition_id": artifact["definition_id"], "output_id": output_id}
    if kind.startswith("metrics/"):
        metric = emit["metrics"][int(match.group(3))]
        fields, static = encoded_attributes(metric.get("attributes", {}), capture)
        temporality, monotonic = INSTRUMENTS[metric["type"]]
        # No definition or output ID: one instrument with one attribute set is one encoding.
        return {
            "version": 1, "kind": "metric", "instrument": metric["type"], "name": metric["name"].lower(),
            "unit": metric.get("unit", ""), "temporality": temporality, "monotonic": monotonic,
            "fields": fields, "static": static,
        }
    node = emit[kind]
    fields, static = encoded_attributes(node.get("attributes", {}), capture)
    require(SPAN_NAME_FIELD not in {item["name"] for item in fields + static}, f"{path}: {SPAN_NAME_FIELD} is reserved")
    if kind == "event":
        return {
            "version": 1, "kind": "event", **ids, "event_name": node["name"],
            "severity": node.get("severity", "info").upper(), "fields": fields, "static": static,
        }
    if kind == "span":
        # The creator: its kind, and SIL's literal span name.
        return {
            "version": 1, "kind": "span", **ids, "span_kind": node["kind"],
            "span_name": {"literal": node["name"]}, "fields": fields, "static": static,
        }
    # An update: no kind (a span's kind is its first contribution's) and the name it sets, if any.
    # Status, links and target are values in the record or the SDK's, never encoding fields.
    name = node.get("name")
    span_name = None
    if isinstance(name, dict):
        require(capture[name["field"]]["type"] == "string", f"{path}: a span name is a string")
        span_name = {"field": SPAN_NAME_FIELD}
        fields = [{"name": SPAN_NAME_FIELD, "type": "string"}, *fields]
    elif name is not None:
        span_name = {"literal": name}
    return {
        "version": 1, "kind": "span", **ids, "span_kind": None, "span_name": span_name,
        "fields": fields, "static": static,
    }


def check_encoding() -> None:
    """Compact Observation format v1: each vector's encoding, canonical JSON and ID follow from its artifact.

    Every event, span, span_update and metric output has one. The first event vectors predate
    `output_id` in a vector: each is an artifact with exactly one output, its event."""
    folder = CORE_CONTRACTS / "encoding/v1"
    require(sorted(p.name for p in folder.glob("*.json")) == list(ENCODING_VECTORS), "encoding/v1: unexpected vector files")
    for name in ENCODING_VECTORS:
        vector = load(folder / name)
        artifact, definition = vector["artifact"], vector["artifact"]["definition"]
        require(artifact["requirements"] == expected_requirements(definition, "python"), f"{name}: requirements")
        normalized = {
            "normalization": artifact["normalization_version"], "language_version": artifact["language_version"],
            "runtime": artifact["requirements"]["runtime"], "definition": definition,
        }
        require(artifact["content_digest"] == "sha256:" + hashlib.sha256(canonical(normalized)).hexdigest(), f"{name}: digest")
        require([o["action_path"] for o in artifact["outputs"]] == expected_output_paths(definition), f"{name}: outputs")
        paths = {o["output_id"]: o["action_path"] for o in artifact["outputs"]}
        if "output_id" in vector:
            require(sorted(vector) == ["artifact", "canonical", "encoding", "encoding_id", "output_id"], f"{name}: keys")
            output_id = vector["output_id"]
            require(output_id in paths, f"{name}: the output is not the artifact's")
        else:
            require(sorted(vector) == ["artifact", "canonical", "encoding", "encoding_id"], f"{name}: keys")
            require(list(paths.values()) == ["/emit/event"], f"{name}: not exactly one independent event")
            output_id = next(iter(paths))
        path = paths.get(output_id, "")
        family = "metric" if "/metrics/" in path else "span" if path.endswith(("/span", "/span_update")) else "event"
        require(name.startswith(f"{family}-"), f"{name}: names a {family} output")
        expected = output_encoding(artifact, output_id, path)
        require(vector["encoding"] == expected, f"{name}: encoding differs from its artifact")
        # The canonical form: sorted keys, no whitespace, non-ASCII as UTF-8, floats as repr writes them.
        text = json.dumps(vector["encoding"], sort_keys=True, separators=(",", ":"), ensure_ascii=False)
        require(vector["canonical"] == text, f"{name}: canonical bytes")
        require(vector["encoding_id"] == hashlib.sha256(text.encode("utf-8")).hexdigest(), f"{name}: encoding ID")


WIRE_FORMAT2_VECTORS = (
    "events.json", "health.json", "invalid.json", "preview-receipt.json", "spans-and-metric-points.json",
)
# Vectors whose entries name the codec's built-in definitions, which travel in the vector.
WIRE_FORMAT2_BUILTIN_VECTORS = ("health.json", "preview-receipt.json")
WIRE_FORMAT2_KEYS = [
    "batch_hex", "definitions", "description", "entries", "header", "otlp_logs_requests_hex", "records", "traces",
]


def check_field_states() -> None:
    """The field-state registry: codes 0, 1, 2, ... in order and each within ``bits``, unique
    snake_case names, ``captured`` as 0 with a value, and a boolean ``has_value`` on each. The
    codec, the consumer's typed writer, the typed-read views and Struct QL each test their own
    codes against it."""
    registry = load(ROOT / "field-states/states.json")
    require(sorted(registry) == ["bits", "description", "states"], "field-states: keys")
    bits, states = registry["bits"], registry["states"]
    require(isinstance(bits, int) and 1 <= bits <= 8, "field-states: bits")
    require(len(states) <= 1 << bits, "field-states: more states than the bits hold")
    names = set()
    for code, state in enumerate(states):
        require(sorted(state) == ["code", "has_value", "name"], f"field-states: state {code} keys")
        require(state["code"] == code, f"field-states: codes are 0, 1, 2, ... (at {code})")
        require(isinstance(state["has_value"], bool), f"field-states: {state['name']} has_value")
        require(re.fullmatch(r"[a-z][a-z_]*", state["name"]) is not None, f"field-states: name {state['name']!r}")
        require(state["name"] not in names, f"field-states: {state['name']} repeated")
        names.add(state["name"])
    require(states[0] == {"code": 0, "name": "captured", "has_value": True}, "field-states: 0 is captured, with a value")


def check_wire_format2() -> None:
    """Compact Observation format 2: each batch is SOC2 hex whose event entries name the shared encodings."""
    folder = ROOT / "wire/format2"
    require(sorted(p.name for p in folder.glob("*.json")) == list(WIRE_FORMAT2_VECTORS), "wire/format2: unexpected vector files")
    hex_digits = set("0123456789abcdef")

    def batch_hex(text: str, where: str, magic: bool = True) -> None:
        require(isinstance(text, str) and set(text) <= hex_digits and len(text) % 2 == 0, f"{where}: not lowercase hex")
        require(not magic or text.startswith(b"SOC2".hex()), f"{where}: not a format 2 batch")

    for name in WIRE_FORMAT2_VECTORS:
        vector = load(folder / name)
        if name == "invalid.json":
            require(sorted(vector) == ["cases", "description"], f"{name}: keys")
            for case in vector["cases"]:
                require(sorted(case) == ["batch_hex", "error", "name", "refused"], f"{name}: case keys")
                # Some invalid cases carry another magic on purpose.
                batch_hex(case["batch_hex"], f"{name}: {case['name']}", magic=False)
                require(case["refused"] in ("batch", "record 0"), f"{name}: {case['name']}: refused")
            continue
        builtins = vector.get("builtin_definitions", [])
        expected_keys = sorted(WIRE_FORMAT2_KEYS + (["builtin_definitions"] if name in WIRE_FORMAT2_BUILTIN_VECTORS else []))
        require(sorted(vector) == expected_keys, f"{name}: keys")
        batch_hex(vector["batch_hex"], name)
        ids = {}
        # The built-in definitions travel in the vector: their ID is the SHA-256 of their
        # canonical JSON, as for any definition, and the canonical text is the sorted, compact form.
        for builtin in builtins:
            canonical = builtin["canonical"]
            require(hashlib.sha256(canonical.encode()).hexdigest() == builtin["encoding_id"], f"{name}: {builtin['name']}: ID")
            require(
                json.dumps(strict_load(canonical), sort_keys=True, separators=(",", ":"), ensure_ascii=False) == canonical,
                f"{name}: {builtin['name']}: not canonical",
            )
            ids[builtin["encoding_id"]] = builtin["name"]
        for reference in vector["definitions"]:
            path = (CORE_CONTRACTS if reference.startswith("encoding/v1/") else ROOT) / reference
            require(path.is_file(), f"{name}: {reference} is missing")
            if path.is_file():
                ids[load(path)["encoding_id"]] = reference
        for entry in vector["entries"]:
            if entry["kind"] == "event":
                require(entry["encoding_id"] in ids, f"{name}: an event entry names no shared encoding")
        events = sum(1 for record in vector["records"] if record["kind"] == "event")
        require(bool(events) == bool(vector["otlp_logs_requests_hex"]), f"{name}: events and OTLP requests disagree")


def main() -> int:
    schema = load(ROOT / "schema/sil-0.1.0.schema.json")
    Draft202012Validator.check_schema(schema)
    validator = Draft202012Validator(schema)
    check_examples(validator)
    check_warnings()
    digests = check_identity()
    for path in sorted((ROOT / "identity").glob("definition-artifact*.example.json")):
        check_artifact(load(path), digests, path.name)
    legacy = ROOT / "identity/ruby-unwind.artifact.json"
    check_artifact(load(legacy), digests, legacy.name)
    states = check_config(digests)
    scope = load(ROOT / "config/full/descriptor.json")["scope"]
    overlays = {}
    for line in (ROOT / "config/changes/payload.jsonl").read_text().splitlines():
        record = strict_load(line)
        if record["kind"] == "overlay":
            overlays[record["overlayId"]] = record["expiresAt"]
    check_records(states, scope, overlays)
    check_health(scope)
    check_preview_receipt(scope)
    check_selection(validator)
    check_encoding()
    check_wire_format2()
    check_field_states()
    if FAILURES:
        print(f"{len(FAILURES)} contract failure(s):")
        for failure in FAILURES:
            print(f"  - {failure}")
        return 1
    print("SIL contract fixtures are consistent.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
