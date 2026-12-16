"""The span and event encodings and span-record merging used by the release Observation
walkthroughs, as the SDK tests build them.
Imported by path from this folder: the walkthroughs run against installed wheels and never import
the test modules."""

from __future__ import annotations

import hashlib
import json
from typing import Any


def canonical(value: Any) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def _node(definition: Any, path: str) -> Any:
    node = definition
    for part in path.strip("/").split("/"):
        node = node[int(part)] if isinstance(node, list) else node[part]
    return node


def span_items(artifact: dict[str, Any]) -> list[dict[str, Any]]:
    """The server's span encodings, one per ``span`` and ``span_update`` output (as the SDK tests'
    ``span_items`` builds them): fields are captured attributes (and an update's captured name),
    statics the literal ones. Without one, a span output is not captured."""
    definition = artifact["definition"]
    items = []
    for output in artifact["outputs"]:
        path = output["action_path"]
        creates = path.endswith("/emit/span")
        if not creates and not path.endswith("/emit/span_update"):
            continue
        node = _node(definition, path)
        prefix = path.split("/emit/")[0]
        parent = _node(definition, prefix) if prefix else definition
        capture = parent.get("capture") or parent.get("start", {}).get("capture", {})
        types_ = {name: spec["type"] for name, spec in capture.items()}
        fields: list[dict[str, Any]] = []
        static: list[dict[str, Any]] = []
        name = {"literal": node["name"]} if isinstance(node.get("name"), str) else None
        if not creates and isinstance(node.get("name"), dict):
            fields.append({"name": "struct.span.name", "type": "string"})
            name = {"field": "struct.span.name"}
        for key, operand in node.get("attributes", {}).items():
            if isinstance(operand, dict):
                fields.append({"name": key, "type": types_[operand["field"]]})
            else:
                kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(operand)]
                static.append({"name": key, "type": kind, "value": operand})
        encoding = {
            "version": 1,
            "kind": "span",
            "definition_id": artifact["definition_id"],
            "output_id": output["output_id"],
            "span_kind": node["kind"] if creates else None,
            "span_name": name,
            "fields": fields,
            "static": static,
        }
        items.append(
            {
                "output": output["output_id"],
                "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(),
                "definition": encoding,
            }
        )
    return items


def event_items(artifact: dict[str, Any]) -> list[dict[str, Any]]:
    """The server's event encodings, one per ``event`` output (as the SDK tests' ``event_items``
    builds them): captured attributes are fields, literal ones statics. Without one, an event
    output is not captured."""
    definition = artifact["definition"]
    items = []
    for output in artifact["outputs"]:
        path = output["action_path"]
        if not path.endswith("/emit/event"):
            continue
        node = _node(definition, path)
        prefix = path.split("/emit/")[0]
        parent = _node(definition, prefix) if prefix else definition
        capture = parent.get("capture") or parent.get("start", {}).get("capture", {})
        types_ = {name: spec["type"] for name, spec in capture.items()}
        fields: list[dict[str, Any]] = []
        static: list[dict[str, Any]] = []
        for key, operand in node.get("attributes", {}).items():
            if isinstance(operand, dict):
                fields.append({"name": key, "type": types_[operand["field"]]})
            else:
                kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(operand)]
                static.append({"name": key, "type": kind, "value": operand})
        encoding = {
            "version": 1, "kind": "event", "definition_id": artifact["definition_id"],
            "output_id": output["output_id"], "event_name": node["name"],
            "severity": node.get("severity", "info").upper(), "fields": fields, "static": static,
        }
        items.append(
            {
                "output": output["output_id"],
                "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(),
                "definition": encoding,
            }
        )
    return items


def decorate(span: dict[str, Any], encodings: dict[str, Any]) -> dict[str, Any]:
    """A decoded span record with its ``name``, merged ``attributes`` and field ``states``, from
    the encodings its contributions name (as the SDK tests' ``_native_spans`` merges them): the
    creating output's literal name, replaced by a later non-empty captured ``struct.span.name``;
    every contribution's statics and fields, last write wins."""
    name: Any = None
    attributes: dict[str, Any] = {}
    states: dict[str, Any] = {}
    for contribution in span["contributions"]:
        encoding = encodings.get(contribution.get("encoding_id"), {})
        literal = (encoding.get("span_name") or {}).get("literal")
        if literal is not None:
            name = literal
        for item in encoding.get("static", ()):
            attributes[item["name"]] = item["value"]
            states.pop(item["name"], None)
        for field, value in zip(encoding.get("fields", ()), contribution["fields"]):
            key = field["name"]
            if isinstance(value, dict):
                if key not in attributes:
                    states[key] = value["state"]
            elif key == "struct.span.name":
                if value:
                    name = value
            else:
                attributes[key] = value
                states.pop(key, None)
    return dict(span, name=name, attributes=attributes, states=states)
