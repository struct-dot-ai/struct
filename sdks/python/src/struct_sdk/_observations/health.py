"""Bounded Observation conditions, independent of SDK setup and captured application data.

The runtime reports conditions and calls collect on its controller thread. Each due condition
leaves as one record of the codec's built-in condition definition (Observation ID, condition
key, coarse reason, detailed code, process sequence, overflow count) and one record per
representative Observation ID (condition key, process sequence, Observation ID). Servers that
advertise support also receive a separate, fixed explanation for refused Python targets.

They go through the sink the runtime attaches, the native event owner's ``offer_health``, which
queues them in the compact queue's health lane, sent by a health-only sender. The consumer adds the batch's stream ID, which names this SDK
start, and derives severity from the reason. Before the native sink first accepts a pass, a pass
without a working sink goes through the SDK's OTel logs path with this reporter's own stream ID.
No network, provider lifecycle, global provider mutation, or host logging occurs here.
"""
from __future__ import annotations

import os
import sys
import threading
import time
from dataclasses import dataclass, replace
from itertools import islice
from typing import Any, Callable, Mapping, Optional, Protocol, Sequence
from uuid import uuid4

from opentelemetry import context
from opentelemetry.context import Context, _SUPPRESS_INSTRUMENTATION_KEY

from struct_sdk import core
from struct_sdk._otel_logs import LogRecord, SeverityNumber, api
from struct_sdk._observations.poller import ConfigClientStatus, ObservationConfigClient

_MAX_INT = (1 << 63) - 1
# The longest string a health record field holds, in UTF-8 bytes: the codec's string bound.
_MAX_TEXT_BYTES = 4096
_REASONS = frozenset({
    "target_pending", "incompatible", "runtime_conflict", "capacity_rejected",
    "installation_failed", "configuration_forbidden", "configuration_unavailable",
    "stopped", "expired", "recovered",
})
_BIND_REASONS = {
    "pending_import": "target_pending", "parameter_not_found": "incompatible",
    "source_required": "incompatible", "source_code_mismatch": "incompatible",
    "operation_ambiguous": "incompatible", "unsupported_capability": "incompatible",
    "span_conflict": "runtime_conflict", "install_failed": "installation_failed",
}
_NO_CONDITION = frozenset({"superseded_before_install", "no_offered_version", "superseded"})

# The codec's built-in health definitions: event names and fields, in order.
CONDITION_EVENT = "struct.observations.health"
CONDITION_FIELDS = ("observation_id", "condition_key", "reason", "code", "process_sequence", "overflow_count")
ID_EVENT = "struct.observations.health.representative_id"
ID_FIELDS = ("condition_key", "process_sequence", "observation_id")
DETAIL_EVENT = "struct.observations.health.detail"
DETAIL_FIELDS = ("condition_key", "process_sequence", "detail_code", "detail")
PREFIX = "struct.observations."
# Reasons the consumer marks INFO, as it derives a condition's severity; every other is WARN.
_INFO_REASONS = frozenset({"recovered", "stopped", "expired"})

# A condition record's values, in the built-in definition's field order.
ConditionRecord = tuple[str, str, str, str, int, int]
# A representative ID record's values: condition key, process sequence, Observation ID.
IdRecord = tuple[str, int, str]
DetailRecord = tuple[str, int, str, str]


class HealthSink(Protocol):
    def __call__(
        self, conditions: list[ConditionRecord], ids: list[IdRecord],
        details: list[DetailRecord] = ..., /,
    ) -> Optional[tuple[int, int]]: ...


# How often an unchanged active condition is attempted again: a heartbeat, so a reader can tell a
# condition still standing from a process that stopped. A change goes out on the next pass. When
# each attempt is delivered within a minute, four minutes leaves a record from every live process
# in each 5-minute window of the Observation health monitor (checked every minute). Health stays
# best-effort: a refused attempt waits for the next heartbeat, with no retry.
HEARTBEAT_SECONDS = 240.0
# Changes of state waiting in order for the next pass. Past it, or past their own byte charge
# (``HealthLimits.max_bytes``), a change is counted in overflow and its condition's latest state is
# sent after the changes waiting.
MAX_TRANSITIONS = 256


@dataclass(frozen=True)
class HealthLimits:
    max_conditions: int = 128
    max_bytes: int = 256 * 1024
    max_ids: int = 32
    repeat_seconds: float = HEARTBEAT_SECONDS


@dataclass(frozen=True)
class HealthStats:
    conditions: int
    state_bytes: int
    overflow: int
    emission_failures: int
    process_sequence: int
    stopped: bool


@dataclass(frozen=True, slots=True)
class _Condition:
    key: str
    observation_id: str
    reason: str
    code: str
    ids: tuple[str, ...]
    detail: tuple[str, str] | None = None
    cleared: bool = False

    def charge(self) -> int:
        # Count owned objects conservatively, including the entry, dict slot and timing state.
        # Repeated strings may be shared, but are charged each time. This is not an RSS claim.
        detail_bytes = sys.getsizeof(self.detail) + sum(map(sys.getsizeof, self.detail)) if self.detail else 0
        return 256 + detail_bytes + sys.getsizeof(self.ids) + sum(sys.getsizeof(value) for value in (
            self.key, self.observation_id, self.reason, self.code, *self.ids,
        ))


@dataclass(slots=True)
class _Entry:
    condition: _Condition
    due: float
    # Its changes waiting to be sent; until none waits, it is not restated on the heartbeat.
    queued: int = 0
    # A change of it was dropped at the queue's bound: its latest state is sent after those waiting.
    dropped: bool = False


@dataclass(frozen=True, slots=True)
class _Transition:
    entry: _Entry
    condition: _Condition


def otel_records(
    conditions: Sequence[ConditionRecord], ids: Sequence[IdRecord], stream_id: str,
    details: Sequence[DetailRecord] = (),
) -> list[LogRecord]:
    """The records as the consumer rebuilds them from the native queue: event name, severity from
    the reason, the definition's fields, the stream ID and a fresh event ID, no body. Only for
    the OTel logs path, when no native queue runs."""
    built = []
    for fields, event, rows in (
        (CONDITION_FIELDS, CONDITION_EVENT, conditions), (ID_FIELDS, ID_EVENT, ids),
        (DETAIL_FIELDS, DETAIL_EVENT, details),
    ):
        for row in rows:
            attributes: dict[str, Any] = {PREFIX + name: value for name, value in zip(fields, row)}
            attributes[PREFIX + "stream_id"] = stream_id
            attributes["log.record.uid"] = uuid4().hex
            warn = event == CONDITION_EVENT and row[2] not in _INFO_REASONS
            severity = SeverityNumber.WARN if warn else SeverityNumber.INFO
            now = time.time_ns()
            built.append(core._ObservationHealthLogRecord(
                timestamp=now, observed_timestamp=now, context=Context(), event_name=event,
                severity_number=severity, severity_text=severity.name, attributes=attributes,
            ))
    return built


def _unsendable(value: str) -> bool:
    """Past the codec's string bound, or with no UTF-8 form (a lone surrogate), which neither
    path can carry."""
    if len(value) > _MAX_TEXT_BYTES:
        return True
    try:
        return len(value.encode("utf-8")) > _MAX_TEXT_BYTES
    except UnicodeEncodeError:
        return True


class ObservationHealth:
    """One process's condition table. report/recover retain facts; collect emits off the hot path.

    Keys identify conditions, not individual records. A caller must reuse the same key for
    recovery. Inputs are SDK-owned scalar facts and finite sequences, never application objects.
    Every change of state waits in order and goes out on the next pass, so a failure that clears
    before it was sent is sent and then recovered; an unchanged active one is restated only on the
    heartbeat. Cleared entries retire only after an emit attempt. The bounded, best-effort stream
    is not a durable transition journal or fleet census.
    """

    def __init__(
        self, provider: Optional[api.LoggerProvider] = None, *, logger: Any = None,
        limits: HealthLimits = HealthLimits(),
        config_client: Optional[ObservationConfigClient] = None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        """Records take the OTel logs path, when no native queue runs, through ``provider``'s
        ``struct.capture`` logger, or through ``logger`` itself: a re-armed child passes the
        parent's rather than call the provider it inherited."""
        self._pid = os.getpid()
        self._logger = (
            logger if logger is not None
            else provider.get_logger("struct.capture") if provider is not None else None
        )
        # This SDK start's identity on the OTel logs path, where no native stream names it.
        self._stream_id = uuid4().hex
        self._limits = HealthLimits(
            max(1, min(128, limits.max_conditions)), max(1024, min(256 * 1024, limits.max_bytes)),
            max(0, min(32, limits.max_ids)), max(1.0, min(HEARTBEAT_SECONDS, limits.repeat_seconds)),
        )
        self._clock = clock
        self._client = config_client
        self._sink: Optional[HealthSink] = None
        # Set once the native queue took a pass: from then on health never changes path, and
        # what it can't take is counted, not sent another way.
        self._native_ran = False
        self._lock = threading.RLock()
        self._collect_lock = threading.Lock()
        self._stop = threading.Event()
        self._entries: dict[str, _Entry] = {}
        self._transitions: list[_Transition] = []
        self._transition_bytes = 0
        self._emitting: tuple[_Condition, ...] = ()
        self._overflow = 0
        self._emission_failures = 0
        self._sequence = 0
        self._config_failure_success_sequence: Optional[int] = None

    def attach(self, sink: HealthSink) -> None:
        """The native queue due records go to. The OTel logs path is only for a process where it
        can't run at all: no sink, or one that took nothing from the start."""
        with self._lock:
            self._sink = sink

    def _state_bytes(self, conditions: Mapping[str, _Condition]) -> int:
        held = list(conditions.values())
        held.extend(item for item in self._emitting if all(item is not kept for kept in held))
        return sys.getsizeof(conditions) + sum(item.charge() for item in held)

    def _store(self, condition: _Condition, now: float) -> None:
        """Keep a condition's new state and queue the change, or count it in overflow when the
        table can't hold it."""
        candidate = {key: entry.condition for key, entry in self._entries.items()}
        candidate[condition.key] = condition
        count = len(candidate) + sum(item.key not in candidate for item in self._emitting)
        if count > self._limits.max_conditions or self._state_bytes(candidate) > self._limits.max_bytes:
            self._overflow = min(_MAX_INT, self._overflow + 1)
            return
        entry = self._entries.get(condition.key)
        if entry is None:
            entry = self._entries[condition.key] = _Entry(condition, now)
        else:
            entry.condition = condition
        charge = condition.charge()
        if len(self._transitions) >= MAX_TRANSITIONS or self._transition_bytes + charge > self._limits.max_bytes:
            self._overflow = min(_MAX_INT, self._overflow + 1)
            entry.dropped = True
            entry.due = now
            return
        entry.dropped = False
        entry.queued += 1
        self._transitions.append(_Transition(entry, condition))
        self._transition_bytes += charge

    def _allowed(self) -> bool:
        # Check PID before touching any inherited locks. A re-armed child builds its own reporter.
        return os.getpid() == self._pid and not self._stop.is_set() and not context.get_value(_SUPPRESS_INSTRUMENTATION_KEY)

    def report(
        self, condition_key: str, *, code: str, reason: Optional[str] = None,
        observation_id: str = "", observation_ids: Sequence[str] = (),
        detail: tuple[str, str] | None = None,
    ) -> None:
        """Retain a condition. ``observation_id`` names the one Observation it is about, empty
        for a condition of the process; ``observation_ids`` are up to 32 representatives of
        the Observations it affects, each sent as its own record."""
        def update() -> None:
            if not self._allowed() or code in _NO_CONDITION:
                return
            coarse = _BIND_REASONS.get(code, reason or code)
            if coarse not in _REASONS or coarse == "recovered":
                return  # Recovery must name a retained condition, never fabricate a clear.
            # Refuse oversized identities instead of truncating two conditions into the same key.
            if any(_unsendable(value) for value in (condition_key, code, observation_id)):
                with self._lock:
                    self._overflow = min(_MAX_INT, self._overflow + 1)
                return
            # Representatives are optional: an ID no record can carry is left out whole.
            ids = tuple(islice((value for value in observation_ids if not _unsendable(value)), self._limits.max_ids))
            condition = _Condition(condition_key, observation_id, coarse, code, ids, detail)
            with self._lock:
                previous = self._entries.get(condition_key)
                if previous is not None and previous.condition == condition:
                    return
                self._store(condition, self._clock())
        core._contain_logged(update, site="observations.health.report")

    def recover(self, condition_key: str) -> None:
        def update() -> None:
            if not self._allowed():
                return
            with self._lock:
                previous = self._entries.get(condition_key)
                if previous is not None and not previous.condition.cleared:
                    self._store(replace(previous.condition, cleared=True), self._clock())
        core._contain_logged(update, site="observations.health.recover")

    def record_config(self, status: ConfigClientStatus) -> None:
        if not self._allowed():
            return
        with self._lock:
            if status.reason is not None:
                self._config_failure_success_sequence = status.successful_poll_sequence
            failed_at = self._config_failure_success_sequence
        if status.reason is not None:
            self.report("configuration", reason=status.reason, code=status.code or status.reason)
        elif status.running and failed_at is not None and status.successful_poll_sequence > failed_at:
            self.recover("configuration")

    def record_installation(
        self, snapshot: Mapping[str, int], *, code: Optional[str] = None,
        observation_ids: Sequence[str] = (), condition_key: str = "installation",
    ) -> None:
        """Consume Lifecycle.drain() and the outcome of the operation just attempted.

        This does not call drain/prepare/activate itself or mutate hooks. The runtime owns that
        scheduling. Per-target binding failures use report with their own stable condition keys.
        """
        if not self._allowed() or ("generation" not in snapshot and (not code or code == "cleanup_pending")):
            return
        if code in _NO_CONDITION:
            return
        # Successful activation can leave obsolete physical masks to clean up. They are inert;
        # cleanup_pending is a local cleanup diagnostic, not a failed logical installation.
        if code == "cleanup_pending":
            code = None
        code = code or ("span_conflict" if snapshot.get("conflicts", 0) else None)
        if code is None:
            self.recover(condition_key)
        else:
            reason = "capacity_rejected" if code == "capacity_rejected" else "installation_failed"
            self.report(condition_key, code=code, reason=reason, observation_ids=observation_ids)

    def collect(self) -> None:
        """One bounded background pass: every change of state waiting, in order, then every
        condition due on its heartbeat or owed its latest state after a dropped change, goes to the
        sink as one record, with one record per representative ID, in a single call. May be called
        manually by an integration's scheduler."""
        if not self._allowed() or not self._collect_lock.acquire(blocking=False):
            return
        in_flight = 0
        try:
            status = self._client.status if self._client is not None else None
            if status is not None:
                self.record_config(status)
            details: list[DetailRecord] = []
            conditions: list[ConditionRecord] = []
            ids: list[IdRecord] = []
            with self._lock:
                sink = self._sink
                now = self._clock()
                # The latest state of each condition sent, retiring ones included, by identity.
                due: dict[int, _Condition] = {}

                def send(item: _Condition) -> None:
                    self._sequence = min(_MAX_INT, self._sequence + 1)
                    sequence = self._sequence
                    conditions.append((item.observation_id, item.key, "recovered" if item.cleared else item.reason,
                                       item.code, sequence, self._overflow))
                    ids.extend((item.key, sequence, identifier) for identifier in item.ids)
                    if item.detail and not item.cleared and status and status.supports_health_detail:
                        code, message = item.detail
                        details.append((item.key, sequence, code, f"{message} Watch the calling Python function instead."))

                # Changes in flight stay on the queue's byte charge until the sink returns.
                transitions, self._transitions = self._transitions, []
                in_flight = sum(transition.condition.charge() for transition in transitions)
                for transition in transitions:
                    transition.entry.queued -= 1
                    if transition.entry.queued == 0:
                        self._settle(transition.entry, now)
                    due[id(transition.entry.condition)] = transition.entry.condition
                    send(transition.condition)
                for entry in tuple(self._entries.values()):
                    if entry.queued or entry.due > now:
                        continue
                    entry.dropped = False
                    self._settle(entry, now)
                    due[id(entry.condition)] = entry.condition
                    send(entry.condition)
                # Records in flight still count against the bounds until the sink returns: each
                # condition's latest state against the table's, its changes against the queue's.
                self._emitting = tuple(due.values())
            if conditions:
                self._emit(sink, conditions, ids, details)
        finally:
            with self._lock:
                self._emitting = ()
                self._transition_bytes -= in_flight
            self._collect_lock.release()

    def _settle(self, entry: _Entry, now: float) -> None:
        """Once a condition's last waiting change is taken: a cleared or one-shot one retires; one
        with a dropped change stays due for its latest state; any other waits for its heartbeat."""
        item = entry.condition
        if entry.dropped:
            entry.due = now
        elif item.cleared or item.reason in {"stopped", "expired"}:
            if self._entries.get(item.key) is entry:
                del self._entries[item.key]
        else:
            entry.due = now + self._limits.repeat_seconds

    def _emit(
        self, sink: Optional[HealthSink], conditions: list[ConditionRecord], ids: list[IdRecord],
        details: list[DetailRecord],
    ) -> None:
        records = len(conditions) + len(ids) + len(details)

        def emit() -> None:
            token = context.attach(context.set_value(_SUPPRESS_INSTRUMENTATION_KEY, True, Context()))
            try:
                taken = None
                if sink is not None:
                    taken = sink(conditions, ids, details) if details else sink(conditions, ids)
                if taken is not None:
                    self._native_ran = True
                elif self._native_ran or self._logger is None:
                    # The native queue stopped taking them (compact turned off, closed): counted,
                    # never sent another way mid-life.
                    taken = (0, records)
                else:
                    # The native queue can't run in this process: the OTel logs path, in the
                    # consumer's shape, under this start's own stream ID.
                    with core._struct_export_scope():
                        for record in otel_records(conditions, ids, self._stream_id, details):
                            self._logger.emit(record)
                    taken = (records, 0)
            except BaseException:
                with self._lock:
                    self._emission_failures = min(_MAX_INT, self._emission_failures + records)
                raise
            finally:
                context.detach(token)
            # Refused by the native queue (counted there too, by reason), or no path at all.
            if taken[1]:
                with self._lock:
                    self._emission_failures = min(_MAX_INT, self._emission_failures + taken[1])
        core._contain_logged(emit, site="observations.health.emit")

    def shutdown(self, timeout_seconds: float = 1.0) -> None:
        if os.getpid() != self._pid:
            return
        self._stop.set()

    def stats(self) -> HealthStats:
        if os.getpid() != self._pid:
            return HealthStats(0, 0, 0, 0, 0, True)
        with self._lock:
            return HealthStats(len(self._entries), self._state_bytes({key: entry.condition for key, entry in self._entries.items()}),
                               self._overflow, self._emission_failures, self._sequence, self._stop.is_set())
