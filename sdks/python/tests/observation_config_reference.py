"""The Python payload parser the SDK used before it moved into ``struct_sdk_native``.

Kept only as the reference the differential tests hold the native parser to: the same packages
must give the same state, or the same rejection code, through both. Copied unchanged from
``config.py`` as it was before the move, apart from imports.
"""

from __future__ import annotations

import hashlib
import json
import zlib
from typing import Any, Iterator, Mapping, Optional

from struct_sdk._observations.config import (
    CAPACITY_REJECTED,
    DEFINITION_FORMAT,
    ConfigLimits,
    ConfigRejected,
    Descriptor,
    Overlay,
    ReceivedConfig,
    _count,
    _invalid,
    _object,
    _strict_json,
    _text,
    _time,
    needs_download,
)

_INFLATE_CHUNK = 64 * 1024


def _canonical(value: Any) -> str:
    """Stable text for comparing parsed JSON. Keeps ``1`` and ``1.0`` different, unlike ``==``."""
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def _payload_lines(descriptor: Descriptor, compressed: bytes, limits: ConfigLimits) -> Iterator[bytes]:
    """Check size and hash, then inflate a chunk at a time, stopping as soon as a limit is passed."""
    if len(compressed) != descriptor.compressed_bytes:
        raise _invalid("size_mismatch")
    if hashlib.sha256(compressed).hexdigest() != descriptor.payload_sha256:
        raise _invalid("hash_mismatch")
    inflater = zlib.decompressobj(wbits=31)  # gzip framing
    decoded = 0
    pending = b""
    fed = 0
    remaining = b""
    try:
        while not inflater.eof:
            # Bounded input too: zlib copies whatever it doesn't consume back out on every call.
            if not remaining:
                remaining = compressed[fed : fed + _INFLATE_CHUNK]
                fed += len(remaining)
            # Bounded output: a payload that inflates past its declared size stops within one chunk.
            chunk = inflater.decompress(remaining, _INFLATE_CHUNK)
            remaining = inflater.unconsumed_tail
            decoded += len(chunk)
            if decoded > descriptor.decoded_bytes:
                raise _invalid("size_mismatch")
            if not chunk and not remaining and fed == len(compressed):
                break
            pending += chunk
            *lines, pending = pending.split(b"\n")
            for line in lines:
                if len(line) > limits.max_record_bytes:
                    raise _invalid("record_too_large")
                yield line
            if len(pending) > limits.max_record_bytes:
                raise _invalid("record_too_large")
    except zlib.error as exc:
        raise _invalid("invalid_payload") from exc
    if not inflater.eof or inflater.unused_data or fed != len(compressed):
        raise _invalid("invalid_payload")
    if decoded != descriptor.decoded_bytes:
        raise _invalid("size_mismatch")
    if pending:
        yield pending


class _Staging:
    """The state being built. Discarded on any rejection, so nothing here touches ``current``."""

    def __init__(
        self,
        current: Optional[ReceivedConfig],
        descriptor: Descriptor,
        request_started: Optional[float],
        limits: ConfigLimits,
    ) -> None:
        self.descriptor = descriptor
        self.limits = limits
        self.request_started = request_started
        same_epoch = current is not None and current.scope.incarnation == descriptor.scope.incarnation
        # What this scope already held: IDs in it are immutable whichever kind of package arrives.
        self.known = current
        self.known_in_epoch = current if same_epoch else None
        carry = current if descriptor.kind == "changes" else None
        self.definitions: dict[str, bytes] = dict(carry.definitions) if carry else {}
        self.observations: dict[str, bytes] = dict(carry.observations) if carry else {}
        self.overlays: dict[str, Overlay] = dict(carry.overlays) if carry else {}
        self.used: dict[str, frozenset[str]] = dict(carry._definitions_used) if carry else {}
        self.seen: set[tuple[str, str]] = set()
        # Only what ``finish`` needs. Holding parsed records here would cost far more than the JSON.
        self.touched: set[str] = set()
        self.overlays_used: set[str] = set()
        self.definitions_added = 0

    def _first_sight(self, record_kind: str, identifier: str) -> None:
        if (record_kind, identifier) in self.seen:
            raise _invalid("duplicate_record")
        self.seen.add((record_kind, identifier))

    def add(self, line: bytes) -> None:
        record = _object(_strict_json(line))
        kind = record.get("kind")
        if kind == "definition":
            self._add_definition(record, line)
        elif kind == "observation":
            self._add_observation(record, line)
        elif kind == "overlay":
            self._add_overlay(record, line)
        elif kind == "removal":
            self._remove(record)
        else:
            raise _invalid("unknown_record")

    def _add_definition(self, record: dict[str, Any], line: bytes) -> None:
        artifact = _object(record.get("artifact"))
        if artifact.get("artifact_format") != DEFINITION_FORMAT:
            raise _invalid("unsupported_format")
        definition_id = _text(artifact, "definition_id")
        self._first_sight("definition", definition_id)
        known = self.known.definitions.get(definition_id) if self.known else None
        # Identical bytes are the usual case on a full update, and need no parsing to confirm.
        if known is not None and known != line and _canonical(json.loads(known)["artifact"]) != _canonical(artifact):
            raise _invalid("immutable_id_mutated")
        # Each one must end up in use, or ``finish`` refuses it as an orphan, so no valid package adds
        # more than can be offered. This counts additions only: a replacement may arrive before the
        # removal of what it replaces.
        self.definitions_added += 1
        if self.definitions_added > self.limits.max_observations * self.limits.max_offers:
            raise ConfigRejected("too_many_definitions", CAPACITY_REJECTED)
        self.definitions[definition_id] = line

    def _add_observation(self, record: dict[str, Any], line: bytes) -> None:
        observation_id = _text(record, "observationId")
        self._first_sight("observation", observation_id)
        incarnation = _text(record, "incarnation")
        stop_serial = _count(record, "stopSerial")
        _count(record, "baselineRevision")
        if not isinstance(record.get("enabled"), bool):
            raise _invalid()
        memberships = record.get("memberships")
        if not isinstance(memberships, list):
            raise _invalid()
        if len(memberships) > self.limits.max_offers:
            raise ConfigRejected("too_many_offers", CAPACITY_REJECTED)
        members: dict[str, tuple[str, str, Optional[str]]] = {}
        for item in memberships:
            membership = _object(item)
            token = _text(membership, "token")
            if token in members:
                raise _invalid("duplicate_record")
            _count(membership, "retirementGeneration")
            owner = _object(membership.get("owner"))
            owner_kind = owner.get("kind")
            if owner_kind not in ("baseline", "overlay") or not isinstance(owner_kind, str):
                raise _invalid()
            overlay_id = _text(owner, "overlayId") if owner_kind == "overlay" else None
            members[token] = (_text(membership, "definitionId"), owner_kind, overlay_id)
        self._check_against_known(observation_id, line, incarnation, stop_serial, members)
        self.touched.add(observation_id)
        if len(self.touched) > self.limits.max_observations:
            raise ConfigRejected("too_many_observations", CAPACITY_REJECTED)
        self.observations[observation_id] = line
        self.used[observation_id] = frozenset(member[0] for member in members.values())
        self.overlays_used.update(member[2] for member in members.values() if member[2] is not None)

    def _check_against_known(
        self,
        observation_id: str,
        line: bytes,
        incarnation: str,
        stop_serial: int,
        members: Mapping[str, tuple[str, str, Optional[str]]],
    ) -> None:
        raw = self.known_in_epoch.observations.get(observation_id) if self.known_in_epoch else None
        if raw is None or raw == line:
            return
        known = json.loads(raw)
        if known["incarnation"] != incarnation:
            return
        if stop_serial < known["stopSerial"]:
            raise _invalid("stale_response")
        for membership in known["memberships"]:
            member = members.get(membership["token"])
            owner = membership["owner"]
            if member is not None and member != (membership["definitionId"], owner["kind"], owner.get("overlayId")):
                raise _invalid("immutable_id_mutated")

    def _add_overlay(self, record: dict[str, Any], line: bytes) -> None:
        overlay_id = _text(record, "overlayId")
        self._first_sight("overlay", overlay_id)
        generation = _count(record, "expiryGeneration")
        expires_at = record.get("expiresAt")
        remaining = max(0.0, (_time(expires_at) - self.descriptor.server_now).total_seconds())
        deadline = None if self.request_started is None else self.request_started + remaining
        known = self.known_in_epoch.overlays.get(overlay_id) if self.known_in_epoch else None
        if known is not None:
            if generation < known.expiry_generation:
                raise _invalid("stale_response")
            # Only a new generation may move a deadline, so repeated polls can't extend one.
            if generation == known.expiry_generation and known.deadline is not None and deadline is not None:
                deadline = min(deadline, known.deadline)
        self.overlays[overlay_id] = Overlay(
            overlay_id=overlay_id,
            revision=_count(record, "revision"),
            expires_at=str(expires_at),
            expiry_generation=generation,
            deadline=deadline,
            record_bytes=len(line),
        )
        if len(self.overlays) > self.limits.max_overlays:
            raise ConfigRejected("too_many_overlays", CAPACITY_REJECTED)

    def _remove(self, record: dict[str, Any]) -> None:
        if self.descriptor.kind != "changes":
            raise _invalid()
        record_kind = record.get("recordKind")
        if record_kind == "observation":
            observation_id = _text(record, "observationId")
            self._first_sight("observation", observation_id)
            if observation_id not in self.observations:
                raise _invalid("missing_reference")
            del self.observations[observation_id]
            del self.used[observation_id]
        elif record_kind == "definition":
            definition_id = _text(record, "definitionId")
            self._first_sight("definition", definition_id)
            if definition_id not in self.definitions:
                raise _invalid("missing_reference")
            del self.definitions[definition_id]
        else:
            raise _invalid("unknown_record")

    def finish(self) -> ReceivedConfig:
        if len(self.observations) > self.limits.max_observations:
            raise ConfigRejected("too_many_observations", CAPACITY_REJECTED)
        # A long run of change packages must not outgrow what one full snapshot may hold. Change
        # packages can't remove an overlay, so only a full package clears them: going over asks for one.
        retained = (
            sum(map(len, self.definitions.values()))
            + sum(map(len, self.observations.values()))
            + sum(overlay.record_bytes for overlay in self.overlays.values())
        )
        if retained > self.limits.max_decoded_bytes:
            raise ConfigRejected("too_much_retained", CAPACITY_REJECTED)
        # Records can arrive in any order, so references are only checked once all have arrived.
        if not self.overlays_used <= self.overlays.keys():
            raise _invalid("missing_reference")
        used = frozenset().union(*self.used.values())
        if not used <= self.definitions.keys():
            raise _invalid("missing_reference")
        # A definition nothing uses would stay in memory for the life of the process.
        if used != self.definitions.keys():
            raise _invalid("orphan_definition")
        return ReceivedConfig(
            scope=self.descriptor.scope,
            revision=self.descriptor.result.revision,
            artifact_id=self.descriptor.result.artifact_id,
            definitions=self.definitions,
            observations=self.observations,
            overlays=self.overlays,
            _definitions_used=self.used,
        )


def apply_package(
    current: Optional[ReceivedConfig],
    descriptor: Descriptor,
    compressed: bytes,
    *,
    request_started: Optional[float],
    limits: ConfigLimits,
) -> ReceivedConfig:
    """Build the state this package produces, or raise ``ConfigRejected``.

    ``request_started`` is the suspend-aware clock reading from just before the descriptor request.
    ``serverNow`` is later than that moment, so transit delay can only make an overlay end early.
    It is None when there is no reliable clock.
    """
    needs_download(current, descriptor)
    staging = _Staging(current, descriptor, request_started, limits)
    for line in _payload_lines(descriptor, compressed, limits):
        staging.add(line)
    return staging.finish()
