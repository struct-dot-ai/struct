"""The compact tier for the overhead benchmark (column
``struct_current_compact``).

The harness loads this file by path under the measured interpreter. ``snapshot`` switches the
tier on the way the server does: it puts an ``encodings`` list beside each definition artifact,
with one item naming the event output it encodes. ``decode`` reads a compact event batch back with
the module customers get (``struct_sdk_native._native.decode_observation_batch``, the codec ingest
uses), so the harness holds no wire format of its own. The SDK's own metric point batches (its
self-metrics) share the batch route with event batches; they are not this tier's output, so
``decode`` skips them and they never count as a tier batch.
"""

from __future__ import annotations

import hashlib
import json
from typing import Any, Optional

USE_CASES = [["events", 0], ["events", 1]]
SIGNAL = "observation_batches"

# Canonical JSON of every encoding ``snapshot`` handed out, which a receiver would know.
_known: list[bytes] = []


def _native() -> Any:
    from struct_sdk_native import _native

    return _native


def unsupported() -> Optional[str]:
    """A reason this build cannot run the tier, or None."""
    try:
        native = _native()
    except ImportError:
        return "no compiled struct_sdk_native module"
    if not hasattr(native, "decode_observation_batch"):
        return "the native module has no compact batch decoder"
    return None


def _canonical(definition: dict[str, Any]) -> str:
    return json.dumps(definition, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def _encoding(artifact: dict[str, Any]) -> dict[str, Any]:
    """The ``encodings`` item the server derives for a point event artifact's event output."""
    definition = artifact["definition"]
    # The item names the output it encodes: the event's, at action path ``/emit/event``.
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/emit/event"]
    event = definition["emit"]["event"]
    fields, static = [], []
    for name, value in event.get("attributes", {}).items():
        if isinstance(value, dict):
            fields.append({"name": name, "type": definition["capture"][value["field"]]["type"]})
        else:
            kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(value)]
            static.append({"name": name, "type": kind, "value": value})
    encoding = {
        "version": 1,
        "kind": "event",
        "definition_id": artifact["definition_id"],
        "output_id": output,
        "event_name": event["name"],
        "severity": event.get("severity", "info").upper(),
        "fields": fields,
        "static": static,
    }
    text = _canonical(encoding)
    _known.append(text.encode())
    return {
        "output": output,
        "id": hashlib.sha256(text.encode()).hexdigest(),
        "definition": encoding,
    }


def snapshot(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The published records with an ``encodings`` list beside each event definition."""
    changed = []
    for record in records:
        if record.get("kind") == "definition" and "event" in record["artifact"]["definition"].get("emit", {}):
            record = {**record, "encodings": [_encoding(record["artifact"])]}
        changed.append(record)
    return changed


def _metric_batch(raw: bytes) -> bool:
    """Whether a batch holds metric points (the SDK's self-metrics, under the codec's built-in
    definitions) rather than events."""
    try:
        _native().decode_metric_batch(raw, [])
    except ValueError:
        return False
    return True


def decode(signal: str, body: bytes) -> Optional[tuple[str, bytes]]:
    """A compact event batch as the uncompressed OTLP logs request it stands for; None for any
    other, a metric point batch on the shared route included."""
    if signal != SIGNAL:
        return None
    import gzip

    raw = gzip.decompress(body)
    try:
        otlp, count, _, _ = _native().decode_observation_batch(raw, list(_known))
    except ValueError:
        if _metric_batch(raw):
            return None
        raise
    if count == 0:
        # No event in it: a metric point batch (self-metrics) the event decoder reads as empty.
        return None
    return "logs", otlp
