"""Native Observation spans for tests that used to read them from a tracer provider: a real SDK
(the ``start`` fixture of the compact event tests), its Observations each installed as their own,
with the span encodings ``span_items`` derives and the event encodings ``event_items`` derives,
and the span and event records read back with the codec.

A decoded record names no span and carries no merged attributes; ``Native.spans`` adds both from
the encodings installed here (the literal name of the creating output, replaced by a later
captured non-empty ``struct.span.name``; every contribution's statics and fields, last write
wins), so a test can say what it checks in the words it used before.
"""

import gzip
import time

from struct_sdk._observations.native_events import otel_span_current
from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES

from ._encodings import canonical
from .test_observation_events_native import event_items
from .test_observation_spans_native import compiled, span_items

from struct_sdk_native import _native  # noqa: E402 - the compact tests skip without the module

COMPLETE = "ended"


class Native:
    """One started SDK whose Observations capture spans natively. ``set_current`` makes the open
    Observation span OpenTelemetry's current span too, as when Struct is the only tracer."""

    def __init__(self, session, *, set_current=False):
        self.session = session
        self.owner = session.owner
        self.lifecycle = session.owner.lifecycle
        self.encodings = {}
        if set_current:
            found = otel_span_current()
            assert found is not None, "the startup check holds for the pinned OpenTelemetry"
            assert session.native.set_span_current(*found)

    def install(self, *definitions, overlay=None, **changes):
        """Each definition is its own Observation (``work-<definition ID>``); returns the
        artifacts in order. With ``overlay``, each membership belongs to that overlay, which
        expires at 2026-11-05T06:45:00Z (set the config client's clock before it)."""
        artifacts = [compiled(definition) for definition in definitions]
        if overlay is not None:
            changes["memberships"] = [
                {"definitionId": a["definition_id"], "token": "member-" + a["definition_id"],
                 "owner": {"kind": "overlay", "overlayId": overlay}, "retirementGeneration": 0}
                for a in artifacts
            ]
            changes["overlays"] = [{"kind": "overlay", "overlayId": overlay, "revision": 1,
                                    "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}]
        encodings = {}
        for artifact in artifacts:
            items = span_items(artifact) + event_items(artifact)
            if items:
                encodings[artifact["definition_id"]] = items
            for item in items:
                self.encodings[item["id"]] = item["definition"]
                if item["definition"].get("kind") == "event":
                    self.session.known[item["id"]] = canonical(item["definition"]).encode()
        self.session.install(artifacts, encodings=encodings, separate=True, **changes)
        return artifacts

    @staticmethod
    def observation(artifact):
        return "work-" + artifact["definition_id"]

    def stop(self, artifact, serial=1):
        return self.lifecycle.stop(self.observation(artifact), "inc", serial)

    def _decorate(self, span):
        name, attributes, states = None, {}, {}
        for contribution in span["contributions"]:
            encoding = self.encodings.get(contribution.get("encoding_id"), {})
            literal = (encoding.get("span_name") or {}).get("literal")
            if literal is not None:
                name = literal
            for item in encoding.get("static", ()):
                attributes[item["name"]] = item["value"]
                states.pop(item["name"], None)
            for field, value in zip(encoding.get("fields", ()), contribution["fields"]):
                key = field["name"]
                if isinstance(value, dict):
                    # As today: a state describes only an attribute no write gave a value.
                    if key not in attributes:
                        states[key] = value["state"]
                elif key == "struct.span.name":
                    if value:
                        name = value
                else:
                    attributes[key] = value
                    states.pop(key, None)
        return dict(span, name=name, attributes=attributes, states=states)

    def spans(self, count=1, *, timeout=10.0):
        """Every span record delivered so far, once at least ``count`` arrived (or the timeout
        passed), each with its ``name``, merged ``attributes`` and field ``states``."""
        until = time.monotonic() + timeout
        while True:
            self.session.flush()
            found = []
            for signal, body in list(self.session.sent):
                if signal == SIGNAL_OBSERVATION_BATCHES:
                    found.extend(_native.decode_observation_spans(gzip.decompress(body)))
            if len(found) >= count or time.monotonic() >= until:
                return [self._decorate(span) for span in found]
            time.sleep(0.05)

    def logs(self):
        """Every Observation event delivered (each a native record in a compact batch), as plain
        records, in arrival order; health records are left out."""
        self.session.flush()
        return [
            record for _, record in self.session.records() if not record["name"].startswith("struct.observations.")
        ]

    def events(self):
        return [record["name"] for record in self.logs()]

    def settled(self):
        """No invocation, open pair or open span left."""
        assert self.lifecycle.drain()["entries"] == 0
        stats = self.session.stats()
        assert stats["spans_open"] == 0 and stats["open_invocation_keys"] == 0, stats
        return stats


def span_id(span_context):
    """An OpenTelemetry span context's span ID as the codec's hex."""
    return "%016x" % span_context.span_id


def trace_id(span_context):
    return "%032x" % span_context.trace_id


def record_span(record):
    """The span ID an event record names (``flat``'s ``trace``), as hex, or None."""
    span = record["trace"][1]
    return span.hex() if span and any(span) else None
