"""The SDK's own Observation counters, sent as native metric points. Never emit health records
about export failure.

Each controller tick reports every counter's cumulative value to the native owner, which adds
what each grew by to its series under the codec's built-in self-metric definitions.
These use the same names, units and attributes as the private meter, with
no private reader, meter provider or thread. Fixed keys keep cardinality bounded. Exporter retries
are one operation, including OTLP partial success.
"""
from __future__ import annotations

import os
from typing import Any, Callable, Mapping

from struct_sdk import core

Entry = tuple[str, list[tuple[str, str]], int]

# Native event attempts that kept their own outcome but were sent without trace context: the read
# could not be proved or its Python call failed (`context_unproven`), or the ddtrace source had no
# span current (`context_empty`).
NOTE_CONTEXT_UNPROVEN = "context_unproven"
NOTE_CONTEXT_EMPTY = "context_empty"
# How the native queue counts a record it refused at admission, or lost before export.
_ADMISSION_CAUSES = frozenset({
    "queue_full", "queue_bytes_full", "snapshot_failed", "after_shutdown", "oversized",
    "queue_unprovisioned", "record_too_large", "queue_reentrant", "compact_off",
})
# How the native health lane counts a health record it refused, or lost before export.
_HEALTH_CAUSES = (
    "queue_full", "queue_bytes_full", "record_too_large", "after_shutdown", "snapshot_failed",
    "encode_failed", "shutdown_abandoned",
)
# The processor and exporter components the standard series name: the native queue, and Rust
# delivery's OTLP/HTTP export.
_PROCESSOR = "struct_sdk_native._native.ObservationEvents"
_EXPORTER = "otlp_http_log_exporter"


def _export_counts(stats: Mapping[str, int], delivered: Mapping[str, Any]) -> tuple[dict[str, int], dict[str, int]]:
    """The ring's events, spans and span updates, and the health lane's records, by processor and
    export outcome.
    An empty processor outcome means the record reached export. Metric points use a separate
    handoff and are counted apart (`point_outcomes` and `metric_<cause>`)."""
    processed: dict[str, int] = {}
    exported: dict[str, int] = {}

    def add(counts: dict[str, int], key: str, count: int) -> None:
        counts[key] = counts.get(key, 0) + count

    for cause in _ADMISSION_CAUSES | {"shutdown_abandoned", "encode_failed"}:
        if count := stats.get(cause, 0):
            if cause == "encode_failed":
                add(exported, cause, count)
                add(processed, "", count)
            else:
                add(processed, cause, count)
    if count := stats.get("abandoned_leases", 0):
        add(processed, "internal_error", count)
    # Rust delivery's outcomes: each batch it took was handed to export, so every record is
    # processed, and exported under its outcome or its last failure's error type.
    for (outcome, cause), count in delivered.get("outcomes", {}).items():
        add(processed, "", count)
        add(exported, cause or outcome, count)
    # Health records wait in a lane of their own and have their own sender: the same counts,
    # from the lane's refusals and that sender's outcomes.
    for cause in _HEALTH_CAUSES:
        if count := stats.get(f"health_{cause}", 0):
            if cause == "encode_failed":
                add(exported, cause, count)
                add(processed, "", count)
            else:
                add(processed, cause, count)
    for (outcome, cause), count in delivered.get("health", {}).get("outcomes", {}).items():
        add(processed, "", count)
        add(exported, cause or outcome, count)
    return processed, exported


class ObservationMetrics:
    def __init__(
        self,
        native: Any,
        report: Callable[[list[Entry]], Any] | None,
        *,
        component_index: int = 0,
    ) -> None:
        """``native`` is the native event owner whose queue and delivery are counted, and
        ``report`` its ``report_self_metrics``; None sends nothing (no native owner, so no
        Observations either). ``component_index`` is a small ordinal, stable across process
        restarts."""
        self._pid = os.getpid()
        self._native = native
        self._report = report
        self._capture: dict[str, int] = {}
        self._component_index = component_index

    def record_capture(self, snapshot: Mapping[str, int]) -> None:
        """Takes the cumulative measured stage counts (e.g. Lifecycle.drain()) and reports every
        counter. Eligible/matched are reported only when the capture owner measures them; absent
        stages emit no invented zero series."""
        if os.getpid() != self._pid:
            return
        self._capture = {
            key: snapshot[key]
            for key in ("eligible", "matched", "admitted", "refused_count", "refused_bytes", "policy_unproven")
            if key in snapshot
        }
        report = self._report
        if report is not None:
            core._contain_logged(lambda: report(self.entries()), site="observations.metrics.report")

    def entries(self) -> list[Entry]:
        """Every self-metric series with its cumulative value."""
        entries: list[Entry] = []
        native = self._native
        stats = native.stats() if native is not None else {}
        processed, exported = _export_counts(stats, native.delivery_stats() if native is not None else {})
        for boundary, counts in (("processor", processed), ("exporter", exported)):
            suffix = "processed" if boundary == "processor" else "exported"
            entries.extend(
                (f"otel.sdk.{boundary}.log.{suffix}", attributes, count)
                for attributes, count in self._export_points(counts, boundary)
            )
        values = self._capture
        for stage in ("eligible", "matched", "admitted"):
            if stage in values:
                entries.append((f"struct.capture.{stage}", [], values[stage]))
        for key, error in (("refused_count", "tracking_count"), ("refused_bytes", "tracking_bytes")):
            if key in values:
                entries.append(("struct.capture.refused", [("error.type", error)], values[key]))
        # Native capture-policy checks that no proof covered, each refusing its capture. One or
        # more checks run per capture, so this counts checks, not captures.
        if "policy_unproven" in values:
            entries.append(("struct.capture.policy_unproven", [], values["policy_unproven"]))
        # Native event attempts, each keeping its own outcome: sent without trace context because
        # the read could not be proved or its Python call failed (`context_unproven`), or read from
        # the ddtrace source with no span current (`context_empty`).
        for note in (NOTE_CONTEXT_UNPROVEN, NOTE_CONTEXT_EMPTY):
            count = stats.get(note, 0)
            if count:
                entries.append((f"struct.capture.{note}", [], count))
        return entries

    def _export_points(self, counts: Mapping[str, int], boundary: str) -> list[tuple[list[tuple[str, str]], int]]:
        component = _PROCESSOR if boundary == "processor" else _EXPORTER
        # Several internal refusal codes have the same standard metric error. Merge those series.
        errors: dict[str, int] = {}
        for outcome, count in counts.items():
            error = {"accepted": "", "after_shutdown": "already_shutdown", "queue_bytes_full": "queue_full"}.get(outcome, outcome)
            if boundary == "processor" and outcome == "shutdown_abandoned":
                error = "already_shutdown"
            errors[error] = errors.get(error, 0) + count
        return [
            (
                [("otel.component.type", component), ("otel.component.name", f"{component}/{self._component_index}")]
                + ([("error.type", error)] if error else []),
                count,
            )
            for error, count in errors.items()
        ]
