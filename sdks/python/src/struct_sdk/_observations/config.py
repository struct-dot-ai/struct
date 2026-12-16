"""Verify a ``struct-config/1`` package and build the state it produces.

A package is a descriptor (JSON) plus a gzip payload of JSON lines. Everything here is pure: no
network, no threads and no shared state. ``apply_package`` builds a whole new ``ReceivedConfig``
or raises ``ConfigRejected``, so a bad package can never leave a half-applied state behind.

The payload is checked, inflated, parsed and staged by ``struct_sdk_native`` with the GIL released,
because a large scope would otherwise hold it for over a hundred milliseconds beside the host's
threads. Python keeps the descriptor and the overlay times, which need ``datetime``.

Records stay as the bytes they arrived in and are parsed only when asked for, because a Python
object tree for a large scope costs several times the size of its JSON.
"""

from __future__ import annotations

import json
import math
import re
import sys
import time
from dataclasses import dataclass, field
from datetime import datetime
from typing import Any, Callable, Mapping, Optional, Union, cast

FORMAT = "struct-config/1"
DEFINITION_FORMAT = "sil-definition/1"

# Where each code leads: the health reason a later change reports it under.
CONFIGURATION_FORBIDDEN = "configuration_forbidden"
CONFIGURATION_UNAVAILABLE = "configuration_unavailable"
CAPACITY_REJECTED = "capacity_rejected"

_SHA256 = re.compile(r"[0-9a-f]{64}")
# Goes into URLs and a header, so a value that can't be sent must not reach the state.
_ARTIFACT_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")


@dataclass(frozen=True)
class ConfigLimits:
    """Starting defaults from the design. Observations follow the dogfood limit, 10k with 4 offers."""

    max_compressed_bytes: int = 256 * 1024 * 1024
    max_decoded_bytes: int = 1024 * 1024 * 1024
    max_record_bytes: int = 1024 * 1024
    max_observations: int = 10_000
    max_offers: int = 4
    max_overlays: int = 100_000


class ConfigRejected(Exception):
    """A package failed verification. The previous verified state stays in force."""

    def __init__(self, code: str, reason: str = CONFIGURATION_UNAVAILABLE) -> None:
        super().__init__(code)
        self.code = code
        self.reason = reason


@dataclass(frozen=True)
class ConfigScope:
    scope_id: str
    service: str
    environment: str
    incarnation: str

    @property
    def tenant_id(self) -> str:
        return self.scope_id


@dataclass(frozen=True)
class ArtifactRef:
    revision: int
    artifact_id: str


@dataclass(frozen=True)
class Descriptor:
    scope: ConfigScope
    kind: str
    base: Optional[ArtifactRef]
    result: ArtifactRef
    head_revision: int
    compressed_bytes: int
    decoded_bytes: int
    payload_sha256: str
    server_now: datetime


@dataclass(frozen=True)
class Overlay:
    """A group of temporary contributions. ``deadline`` is on the client's suspend-aware clock.

    ``deadline`` is None when this machine has no reliable clock: temporary capture is then
    unavailable, because nothing could end it on time. ``record_bytes`` is the size of the record it
    came from, which is what it counts for against the limit on retained state.
    """

    overlay_id: str
    revision: int
    expires_at: str
    expiry_generation: int
    deadline: Optional[float]
    record_bytes: int


@dataclass(frozen=True)
class ReceivedConfig:
    """One verified configuration, as received. Says nothing about what got installed."""

    scope: ConfigScope
    revision: int
    artifact_id: str
    definitions: Mapping[str, bytes]
    observations: Mapping[str, bytes]
    overlays: Mapping[str, Overlay]
    # The definition IDs each observation uses, to check removals without parsing every record.
    _definitions_used: Mapping[str, frozenset[str]]
    # ``encoding``'s answers: each definition record is parsed for its block once per configuration.
    # Never passed in: `dataclasses.replace` gives a copy an empty cache of its own. It holds at
    # most each definition's block once, so no more than the definition records it came from.
    _encodings: dict[str, Optional[dict[str, str]]] = field(
        default_factory=dict, init=False, compare=False, repr=False
    )

    def definition(self, definition_id: str) -> dict[str, Any]:
        """The ``sil-definition/1`` artifact, parsed now. Raises KeyError if it isn't here."""
        artifact: dict[str, Any] = json.loads(self.definitions[definition_id])["artifact"]
        return artifact

    def encoding(self, definition_id: str) -> Optional[dict[str, str]]:
        """The compact encoding the server sent beside this definition's independent event output
        (`/emit/event`), or None: that output's entry of ``event_encodings``.

        The block is optional and sits beside the artifact, never in it. Returns its ID and its
        definition as canonical JSON text, the form its ID is the hash of. Nothing here checks them:
        the native module does when it prepares a binding. A missing or unreadable block only means
        the definition has no compact path, and never refuses the snapshot.
        """
        if definition_id in self._encodings:
            return self._encodings[definition_id]
        found = next(
            (block for path, block in self._event_blocks(definition_id).values() if path == "/emit/event"), None
        )
        self._encodings[definition_id] = found
        return found

    def event_encodings(self, definition_id: str) -> dict[str, dict[str, str]]:
        """Each event output's compact encoding the server sent beside this definition, by output
        ID (``id`` and canonical ``definition``, as ``encoding`` returns one): for a single event,
        every event of a point definition with several outputs, and a paired definition's event
        rules. Outputs without a usable block are left out; nothing here refuses the snapshot."""
        return {output: block for output, (_, block) in self._event_blocks(definition_id).items()}

    def _event_blocks(self, definition_id: str) -> dict[str, tuple[str, dict[str, str]]]:
        """The one reader of a record's `encodings` list: each event output's usable block, by
        output ID, with the output's action path."""
        found: dict[str, tuple[str, dict[str, str]]] = {}
        try:
            text = self.definitions[definition_id]
            # Most records carry no list (the server's switch is off): don't parse them again.
            if (b'"encodings"' if isinstance(text, bytes) else '"encodings"') not in text:
                return found
            record = json.loads(text)
            events = {
                o["output_id"]: str(o["action_path"])
                for o in record["artifact"]["outputs"]
                if str(o["action_path"]).endswith("/emit/event")
            }
            items = record["encodings"]
        except (KeyError, ValueError, TypeError, RecursionError):
            return {}
        if not isinstance(items, list):
            return {}
        # Each item stands alone, as Rust's `encoding_blocks` reads them: a malformed one is
        # skipped and the other outputs keep their encodings.
        for item in items:
            if not isinstance(item, dict) or not isinstance(item.get("output"), str) or item["output"] not in events:
                continue
            identifier, definition = item.get("id"), item.get("definition")
            if not isinstance(identifier, str) or not isinstance(definition, dict):
                continue
            try:
                text = json.dumps(definition, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False)
                identifier.encode()  # An ID with no UTF-8 form cannot be sent to the native module.
                text.encode()  # A lone surrogate has no UTF-8 form, so no ID.
            except (ValueError, TypeError, RecursionError):
                continue
            found[item["output"]] = (events[item["output"]], {"id": identifier, "definition": text})
        return found

    def definitions_used(self) -> Mapping[str, frozenset[str]]:
        """The definition IDs each observation's memberships name."""
        return self._definitions_used

    def observation(self, observation_id: str) -> dict[str, Any]:
        """The observation record, parsed now. Raises KeyError if it isn't here."""
        record: dict[str, Any] = json.loads(self.observations[observation_id])
        return record


def suspend_aware_clock() -> Optional[Callable[[], float]]:
    """A clock that keeps counting while the machine sleeps, or None if there isn't one.

    ``time.monotonic`` stops during suspend on Linux, so an overlay would outlive its deadline.
    On macOS ``CLOCK_MONOTONIC`` keeps counting, unlike ``CLOCK_UPTIME_RAW``.
    """
    clock_id = {"linux": "CLOCK_BOOTTIME", "darwin": "CLOCK_MONOTONIC"}.get(sys.platform)
    identifier = getattr(time, clock_id, None) if clock_id else None
    if identifier is None:
        return None

    def read() -> float:
        return time.clock_gettime(identifier)

    try:
        read()
    except OSError:  # A sandbox can refuse the call even where the constant exists.
        return None
    return read


def _invalid(code: str = "invalid_record") -> ConfigRejected:
    return ConfigRejected(code)


def _strict_json(raw: bytes) -> Any:
    def no_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        result: dict[str, Any] = {}
        for key, value in pairs:
            if key in result:
                raise ValueError("duplicate key")
            result[key] = value
        return result

    def no_constants(_: str) -> None:
        raise ValueError("not JSON")

    # The same number rules as the SIL contract's parser (R43), which the compiler follows. Types stay
    # as written, because a definition's identity tells 1 and 1.0 apart.
    def finite(text: str) -> float:
        number = float(text)
        if math.isinf(number):
            raise ValueError("not finite")
        return number

    def signed_64_bit(text: str) -> int:
        if len(text) > 20:  # A sign and 19 digits, checked first so int() never sees a long run.
            raise ValueError("out of range")
        number = int(text)
        if not -(2**63) <= number < 2**63:
            raise ValueError("out of range")
        return number

    try:
        return json.loads(
            raw.decode("utf-8"),
            object_pairs_hook=no_duplicate_keys,
            parse_constant=no_constants,
            parse_float=finite,
            parse_int=signed_64_bit,
        )
    except (ValueError, RecursionError) as exc:
        raise _invalid() from exc


def _object(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise _invalid()
    return value


def _text(record: Mapping[str, Any], key: str) -> str:
    value = record.get(key)
    if not isinstance(value, str) or not value:
        raise _invalid()
    return value


def _scope_id(scope_record: Mapping[str, Any]) -> str:
    """Resolve the opaque scope identifier: ``scopeId`` (preferred) or ``tenantId`` (fallback)."""
    has_scope_id = "scopeId" in scope_record
    has_tenant_id = "tenantId" in scope_record
    if has_scope_id and has_tenant_id:
        scope_id = _text(scope_record, "scopeId")
        if scope_id != _text(scope_record, "tenantId"):
            raise _invalid()
        return scope_id
    if has_scope_id:
        return _text(scope_record, "scopeId")
    if has_tenant_id:
        return _text(scope_record, "tenantId")
    raise _invalid()


def _count(record: Mapping[str, Any], key: str) -> int:
    value = record.get(key)
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise _invalid()
    return value


def _time(value: Any) -> datetime:
    if not isinstance(value, str):
        raise _invalid()
    try:
        parsed = datetime.fromisoformat(value[:-1] + "+00:00" if value.endswith("Z") else value)
    except ValueError as exc:
        raise _invalid() from exc
    if parsed.tzinfo is None:
        raise _invalid()
    return parsed


def _artifact_ref(value: Any) -> ArtifactRef:
    record = _object(value)
    artifact_id = _text(record, "artifactId")
    if _ARTIFACT_ID.fullmatch(artifact_id) is None:
        raise _invalid()
    return ArtifactRef(revision=_count(record, "revision"), artifact_id=artifact_id)


@dataclass(frozen=True)
class Disabled:
    """An authenticated policy withdrawal: this client may hold no configuration.

    It arrives as a ``struct-config/1`` descriptor of kind ``disabled`` on a 200, so it can only come
    from the endpoint the key authenticated with. Failures of any status never produce one.
    """

    scope_id: str
    code: str
    message: str
    server_now: datetime

    @property
    def tenant_id(self) -> str:
        return self.scope_id


DISABLED_KIND = "disabled"
_MAX_DISABLED_MESSAGE = 512


def parse_config_response(
    raw: bytes, *, service: str, environment: str, limits: ConfigLimits
) -> Union[Descriptor, Disabled]:
    """Parse a 200 from the config route: a package descriptor, or a policy withdrawal."""
    record = _strict_json(raw)
    if not isinstance(record, dict):
        raise _invalid("invalid_descriptor")
    if record.get("format") != FORMAT:
        raise _invalid("unsupported_format")
    if record.get("kind") == DISABLED_KIND:
        return _parse_disabled(record, service=service, environment=environment)
    return _parse_descriptor(record, service=service, environment=environment, limits=limits)


def _parse_disabled(record: dict[str, Any], *, service: str, environment: str) -> Disabled:
    try:
        scope_record = _object(record.get("scope"))
        reason = _object(record.get("reason"))
        disabled = Disabled(
            scope_id=_scope_id(scope_record),
            code=_text(reason, "code"),
            message=_text(reason, "message")[:_MAX_DISABLED_MESSAGE],
            server_now=_time(record.get("serverNow")),
        )
        if _text(scope_record, "service") != service or _text(scope_record, "environment") != environment:
            raise _invalid("wrong_scope")
    except ConfigRejected as exc:
        raise _invalid(exc.code if exc.code == "wrong_scope" else "invalid_descriptor") from exc
    return disabled


def parse_descriptor(raw: bytes, *, service: str, environment: str, limits: ConfigLimits) -> Descriptor:
    """Check a descriptor on its own, before any payload is downloaded."""
    record = _strict_json(raw)
    if not isinstance(record, dict):
        raise _invalid("invalid_descriptor")
    if record.get("format") != FORMAT:
        raise _invalid("unsupported_format")
    return _parse_descriptor(record, service=service, environment=environment, limits=limits)


def _parse_descriptor(record: dict[str, Any], *, service: str, environment: str, limits: ConfigLimits) -> Descriptor:
    try:
        scope_record = _object(record.get("scope"))
        scope = ConfigScope(
            scope_id=_scope_id(scope_record),
            service=_text(scope_record, "service"),
            environment=_text(scope_record, "environment"),
            incarnation=_text(scope_record, "incarnation"),
        )
        kind = record.get("kind")
        if kind not in ("full", "changes") or not isinstance(kind, str):
            raise _invalid()
        base_record = record.get("base")
        if (base_record is None) != (kind == "full"):
            raise _invalid()
        descriptor = Descriptor(
            scope=scope,
            kind=kind,
            base=None if base_record is None else _artifact_ref(base_record),
            result=_artifact_ref(record.get("result")),
            head_revision=_count(_object(record.get("head")), "revision"),
            compressed_bytes=_count(record, "compressedBytes"),
            decoded_bytes=_count(record, "decodedBytes"),
            payload_sha256=_text(record, "payloadSha256"),
            server_now=_time(record.get("serverNow")),
        )
    except ConfigRejected as exc:
        raise _invalid("invalid_descriptor") from exc
    if _SHA256.fullmatch(descriptor.payload_sha256) is None:
        raise _invalid("invalid_descriptor")
    if descriptor.head_revision < descriptor.result.revision:
        raise _invalid("invalid_descriptor")
    if descriptor.base is not None and descriptor.base.revision >= descriptor.result.revision:
        raise _invalid("invalid_descriptor")
    if scope.service != service or scope.environment != environment:
        raise _invalid("wrong_scope")
    if descriptor.compressed_bytes > limits.max_compressed_bytes or descriptor.decoded_bytes > limits.max_decoded_bytes:
        raise _invalid("payload_too_large")
    return descriptor


def needs_download(current: Optional[ReceivedConfig], descriptor: Descriptor) -> bool:
    """Whether this descriptor moves us forward. False if it names what we already hold."""
    if current is None:
        if descriptor.kind != "full":
            raise _invalid("base_mismatch")
        return True
    if descriptor.scope.scope_id != current.scope.scope_id:
        raise _invalid("wrong_scope")
    if descriptor.scope.incarnation != current.scope.incarnation:
        # The scope was recreated: its revisions start again, and only a full package can apply.
        if descriptor.kind != "full":
            raise _invalid("wrong_scope")
        return True
    if descriptor.result.revision < current.revision:
        raise _invalid("stale_response")
    if descriptor.result == ArtifactRef(current.revision, current.artifact_id):
        return False
    # A full snapshot can share a revision with the changes package that got us there, under its
    # own artifact ID. It describes the same state, so it applies like any other full package.
    if descriptor.kind == "changes" and descriptor.base != ArtifactRef(current.revision, current.artifact_id):
        raise _invalid("base_mismatch")
    return True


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

    Only runs where native capture is available: the runtime starts no config client otherwise.
    """
    from struct_sdk_native._native import parse_config_package

    needs_download(current, descriptor)
    same_epoch = current is not None and current.scope.incarnation == descriptor.scope.incarnation
    held = None
    if current is not None:
        overlays = [
            (overlay_id, overlay, overlay.expiry_generation, overlay.record_bytes)
            for overlay_id, overlay in current.overlays.items()
        ]
        # Always plain dicts: only ``apply_package`` builds a ReceivedConfig's mappings, and native
        # reads nothing else, so no other mapping's code can run inside it.
        held = (
            cast("dict[str, bytes]", current.definitions),
            cast("dict[str, bytes]", current.observations),
            overlays,
            cast("dict[str, frozenset[str]]", current._definitions_used),
        )
    state, times, refusal = parse_config_package(
        bytes(compressed),
        (descriptor.compressed_bytes, descriptor.decoded_bytes, descriptor.payload_sha256, descriptor.kind == "changes"),
        (
            limits.max_record_bytes,
            limits.max_observations,
            limits.max_offers,
            limits.max_overlays,
            limits.max_decoded_bytes,
        ),
        held,
        same_epoch,
    )
    # These overlays reached their time check before anything native refused, so check them first.
    for expires_at in times:
        _time(expires_at)
    if refusal is not None:
        code, capacity = refusal
        raise ConfigRejected(code, CAPACITY_REJECTED) if capacity else _invalid(code)
    assert state is not None  # Set whenever nothing was refused.
    definitions, observations, used, staged = state
    known_overlays = current.overlays if current is not None and same_epoch else {}
    overlays: dict[str, Overlay] = {}
    for overlay_id, entry in staged.items():
        if isinstance(entry, Overlay):
            overlays[overlay_id] = entry
            continue
        revision, expires_at, generation, record_bytes = entry
        remaining = max(0.0, (_time(expires_at) - descriptor.server_now).total_seconds())
        deadline = None if request_started is None else request_started + remaining
        known = known_overlays.get(overlay_id)
        # Only a new generation may move a deadline, so repeated polls can't extend one.
        if known is not None and generation == known.expiry_generation and known.deadline is not None and deadline is not None:
            deadline = min(deadline, known.deadline)
        overlays[overlay_id] = Overlay(
            overlay_id=overlay_id,
            revision=revision,
            expires_at=expires_at,
            expiry_generation=generation,
            deadline=deadline,
            record_bytes=record_bytes,
        )
    return ReceivedConfig(
        scope=descriptor.scope,
        revision=descriptor.result.revision,
        artifact_id=descriptor.result.artifact_id,
        definitions=definitions,
        observations=observations,
        overlays=overlays,
        _definitions_used=used,
    )
