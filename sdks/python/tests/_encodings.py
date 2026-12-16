"""The compact ``encoding`` block the server derives for a standalone event definition, restated
for tests. Imports nothing from the test modules, so any of them can use it."""

import hashlib
import json


def canonical(definition):
    return json.dumps(definition, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def block_for(definition):
    return {"id": hashlib.sha256(canonical(definition).encode()).hexdigest(), "definition": definition}


def standalone(artifact):
    """Whether the artifact is a point definition with one event as its only output."""
    definition = artifact["definition"]
    return "at" in definition and set(definition.get("emit", {})) == {"event"}


def encoding_block(artifact):
    """The ``encoding`` block the server derives for a point event artifact (its rules, restated)."""
    definition = artifact["definition"]
    event = definition["emit"]["event"]
    fields, static = [], []
    for name, value in event.get("attributes", {}).items():
        if isinstance(value, dict):
            fields.append({"name": name, "type": definition["capture"][value["field"]]["type"]})
        else:
            kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(value)]
            static.append({"name": name, "type": kind, "value": value})
    return block_for(
        {
            "version": 1,
            "kind": "event",
            "definition_id": artifact["definition_id"],
            "output_id": artifact["outputs"][0]["output_id"],
            "event_name": event["name"],
            "severity": event.get("severity", "info").upper(),
            "fields": fields,
            "static": static,
        }
    )
