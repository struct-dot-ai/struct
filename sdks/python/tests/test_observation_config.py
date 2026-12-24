"""The observations config client, against the shared contract fixtures.

These client contract tests run against the shared fixture files in
``contracts/sil/config/`` and a real local HTTP server that serves them.
"""

from __future__ import annotations

import gzip
import hashlib
import http.server
import json
import logging
import os
import random
import socket
import subprocess
import sys
import threading
import time
import tracemalloc
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any, Callable, Iterable, Iterator, Optional, Union
from urllib.parse import parse_qs, urlsplit

import pytest
import requests
from opentelemetry import context as otel_context
from opentelemetry import trace
from opentelemetry.context import _SUPPRESS_INSTRUMENTATION_KEY
from opentelemetry.instrumentation.requests import RequestsInstrumentor
from opentelemetry.instrumentation.urllib3 import URLLib3Instrumentor
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

from struct_sdk._observations.config import (
    ConfigLimits,
    ConfigRejected,
    ConfigScope,
    Descriptor,
    ReceivedConfig,
    apply_package,
    needs_download,
    parse_descriptor,
    suspend_aware_clock,
)
from struct_sdk._observations.identity import client_identity_headers, sdk_version
from struct_sdk._observations.poller import (
    BASE_ARTIFACT_HEADER,
    MAX_RETRY_AFTER_SECONDS,
    ObservationConfigClient,
    can_read_configuration,
    resolve_api_url,
    scope_from_resource,
)

# Packages are parsed by the compiled native module, which the pure-Python CI job doesn't build.
try:
    from struct_sdk_native._native import parse_config_package as _native_parser
except ImportError:
    _native_parser = None
if _native_parser is None:
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("the configuration parser requires the compiled native module")
    pytest.skip("the configuration parser requires the compiled native module", allow_module_level=True)

CONFIG = Path(__file__).resolve().parents[3] / "contracts/sil" / "config"
LIMITS = ConfigLimits()
SERVICE = "acme-api"
ENVIRONMENT = "production"
TENANT = "tenant_1"
KEY = "sk-test-key"
# The native parser's inflating step, in bytes of input and of output.
INFLATE_CHUNK = 64 * 1024


@dataclass(frozen=True)
class Package:
    descriptor: bytes
    compressed: bytes

    @property
    def fields(self) -> dict[str, Any]:
        result: dict[str, Any] = json.loads(self.descriptor)
        return result

    def parsed(self) -> Descriptor:
        return parse_descriptor(self.descriptor, service=SERVICE, environment=ENVIRONMENT, limits=LIMITS)


def fixture(name: str) -> Package:
    folder = CONFIG / name
    return Package((folder / "descriptor.json").read_bytes(), (folder / "payload.jsonl.gz").read_bytes())


def fixture_lines(name: str) -> list[bytes]:
    return (CONFIG / name / "payload.jsonl").read_bytes().splitlines()


def build(base_name: str, lines: list[bytes], **descriptor_fields: Any) -> Package:
    """A package from the fixture's descriptor, with these records and correct sizes and hash."""
    decoded = b"".join(line + b"\n" for line in lines)
    compressed = gzip.compress(decoded)
    fields = {
        **fixture(base_name).fields,
        "compressedBytes": len(compressed),
        "decodedBytes": len(decoded),
        "payloadSha256": hashlib.sha256(compressed).hexdigest(),
        **descriptor_fields,
    }
    return Package(json.dumps(fields).encode(), compressed)


def record_of(line: bytes) -> dict[str, Any]:
    result: dict[str, Any] = json.loads(line)
    return result


def edited(line: bytes, **changes: Any) -> bytes:
    return json.dumps({**record_of(line), **changes}).encode()


def apply(package: Package, current: Optional[ReceivedConfig] = None, started: Optional[float] = 1000.0) -> ReceivedConfig:
    return apply_package(current, package.parsed(), package.compressed, request_started=started, limits=LIMITS)


def rejected_code(package: Package, current: Optional[ReceivedConfig] = None) -> str:
    with pytest.raises(ConfigRejected) as caught:
        apply(package, current)
    return caught.value.code


@pytest.fixture
def full() -> ReceivedConfig:
    return apply(fixture("full"))


# ---------------------------------------------------------------- full and changes packages


def test_the_full_fixture_produces_its_published_state(full: ReceivedConfig) -> None:
    assert (full.revision, full.artifact_id) == (104, "artifact_104")
    assert full.scope == ConfigScope("tenant_1", SERVICE, ENVIRONMENT, "scope_inc_1")
    assert set(full.observations) == {
        "query.count.started",
        "query.count.telemetry",
        "checkout.started",
        "query.count.retired",
    }
    assert len(full.definitions) == 5
    assert full.overlays == {}
    assert [m["token"] for m in full.observation("query.count.started")["memberships"]] == ["mem_b2", "mem_b1"]
    assert full.definition("def_c83f077534a373cb63a0a91969fdce54")["definition"]["target"]["symbol"] == "checkout"


def test_records_stay_as_the_bytes_they_arrived_in(full: ReceivedConfig) -> None:
    lines = {record_of(line).get("observationId"): line for line in fixture_lines("full")}
    assert full.observations["checkout.started"] == lines["checkout.started"]


def test_the_changes_fixture_applies_on_the_full_fixture(full: ReceivedConfig) -> None:
    after = apply(fixture("changes"), full, started=5000.0)

    assert (after.revision, after.artifact_id) == (105, "artifact_105")
    assert set(after.observations) == {
        "query.count.started",
        "query.count.telemetry",
        "checkout.started",
        "job.debug",
    }
    assert "def_cda522d4353b166cc2dee84673307b4e" not in after.definitions
    assert "def_e1dffc8709f31a4987c8a88334107e89" in after.definitions
    assert len(after.definitions) == 6
    # A baseline and an overlay offer stay separate, in the published order.
    started = after.observation("query.count.started")["memberships"]
    assert [m["owner"]["kind"] for m in started] == ["overlay", "baseline", "baseline"]
    # The record this package didn't mention is carried over untouched.
    assert after.observations["checkout.started"] == full.observations["checkout.started"]
    # The base state is not modified.
    assert "query.count.retired" in full.observations
    assert full.revision == 104


def test_a_fixture_descriptor_matches_its_payload_bytes() -> None:
    for name in ("full", "changes"):
        package = fixture(name)
        descriptor = package.parsed()
        assert descriptor.compressed_bytes == len(package.compressed)
        assert descriptor.decoded_bytes == len(gzip.decompress(package.compressed))
        assert descriptor.payload_sha256 == hashlib.sha256(package.compressed).hexdigest()


# ------------------------------------------------------------------------------ base mismatch


def test_a_changes_package_needs_a_base(full: ReceivedConfig) -> None:
    assert rejected_code(fixture("changes"), None) == "base_mismatch"


def test_a_changes_package_on_another_artifact_is_refused(full: ReceivedConfig) -> None:
    fields = fixture("changes").fields
    wrong_artifact = Package(
        json.dumps({**fields, "base": {"revision": 104, "artifactId": "artifact_other"}}).encode(),
        fixture("changes").compressed,
    )
    assert rejected_code(wrong_artifact, full) == "base_mismatch"


def test_a_changes_package_on_another_revision_is_refused(full: ReceivedConfig) -> None:
    fields = fixture("changes").fields
    wrong_revision = Package(
        json.dumps({**fields, "base": {"revision": 103, "artifactId": "artifact_104"}}).encode(),
        fixture("changes").compressed,
    )
    assert rejected_code(wrong_revision, full) == "base_mismatch"


# --------------------------------------------------------------- bad hash and oversized input


def test_a_payload_that_differs_from_its_hash_is_refused(full: ReceivedConfig) -> None:
    good = fixture("full")
    tampered = bytearray(good.compressed)
    tampered[len(tampered) // 2] ^= 0xFF
    assert rejected_code(Package(good.descriptor, bytes(tampered))) == "hash_mismatch"


def test_a_descriptor_with_a_wrong_hash_is_refused() -> None:
    good = fixture("full")
    wrong = json.dumps({**good.fields, "payloadSha256": "0" * 64}).encode()
    assert rejected_code(Package(wrong, good.compressed)) == "hash_mismatch"


def test_a_payload_of_another_length_is_refused_before_inflating() -> None:
    good = fixture("full")
    assert rejected_code(Package(good.descriptor, good.compressed + b"x")) == "size_mismatch"
    assert rejected_code(Package(good.descriptor, good.compressed[:-1])) == "size_mismatch"


def test_declared_sizes_over_the_limits_are_refused_without_a_download() -> None:
    limits = ConfigLimits(max_compressed_bytes=1000, max_decoded_bytes=1_000_000)
    with pytest.raises(ConfigRejected) as caught:
        parse_descriptor(fixture("full").descriptor, service=SERVICE, environment=ENVIRONMENT, limits=limits)
    assert caught.value.code == "payload_too_large"

    limits = ConfigLimits(max_compressed_bytes=1_000_000, max_decoded_bytes=1000)
    with pytest.raises(ConfigRejected) as caught:
        parse_descriptor(fixture("full").descriptor, service=SERVICE, environment=ENVIRONMENT, limits=limits)
    assert caught.value.code == "payload_too_large"


def test_a_payload_inflating_past_its_declared_size_stops_early() -> None:
    bomb = gzip.compress(b"\n" * (50 * 1024 * 1024))
    fields = {
        **fixture("full").fields,
        "compressedBytes": len(bomb),
        "decodedBytes": 100,
        "payloadSha256": hashlib.sha256(bomb).hexdigest(),
    }
    package = Package(json.dumps(fields).encode(), bomb)
    tracemalloc.start()
    try:
        assert rejected_code(package) == "size_mismatch"
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert peak < 5 * 1024 * 1024, "inflated far more than the first chunk"


# Bounded inflating input is by construction in the native parser: it feeds zlib one 64 KiB slice at
# a time, as the Python one did (``config_package.rs``).


def test_a_payload_shorter_than_its_declared_size_is_refused() -> None:
    package = build("full", fixture_lines("full"))
    wrong = json.dumps({**package.fields, "decodedBytes": package.fields["decodedBytes"] + 1}).encode()
    assert rejected_code(Package(wrong, package.compressed)) == "size_mismatch"


def test_a_record_over_the_limit_is_refused() -> None:
    long_line = json.dumps({"kind": "overlay", "padding": "x" * 2000}).encode()
    package = build("full", [long_line])
    limits = ConfigLimits(max_record_bytes=1000)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
    assert caught.value.code == "record_too_large"


def test_a_record_over_the_limit_with_no_newline_is_refused() -> None:
    decoded = b"x" * 3 * 64 * 1024
    compressed = gzip.compress(decoded)
    fields = {
        **fixture("full").fields,
        "compressedBytes": len(compressed),
        "decodedBytes": len(decoded),
        "payloadSha256": hashlib.sha256(compressed).hexdigest(),
    }
    package = Package(json.dumps(fields).encode(), compressed)
    limits = ConfigLimits(max_record_bytes=1000)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
    assert caught.value.code == "record_too_large"


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param(b"not gzip at all", id="not_gzip"),
        pytest.param(gzip.compress(b"")[:-4], id="truncated"),
        pytest.param(gzip.compress(b"") + b"trailing", id="trailing_bytes"),
        pytest.param(gzip.compress(b"") + b"x" * 200_000, id="trailing_bytes_past_the_first_chunk"),
        pytest.param(gzip.compress(b"") + gzip.compress(b""), id="second_gzip_member"),
    ],
)
def test_malformed_gzip_is_refused(payload: bytes) -> None:
    fields = {
        **fixture("full").fields,
        "compressedBytes": len(payload),
        "decodedBytes": 0,
        "payloadSha256": hashlib.sha256(payload).hexdigest(),
    }
    assert rejected_code(Package(json.dumps(fields).encode(), payload)) == "invalid_payload"


def test_trailing_bytes_starting_exactly_on_an_input_chunk_are_refused() -> None:
    # The gzip stream ends exactly where one input chunk does, so zlib never sees what follows. The
    # body has no newline, so no record is read before the end of the stream is checked.
    body = next(
        candidate
        for candidate in (b"x" * size for size in range(INFLATE_CHUNK - 136, INFLATE_CHUNK))
        if len(gzip.compress(candidate, compresslevel=0)) == INFLATE_CHUNK
    )
    payload = gzip.compress(body, compresslevel=0) + b"x"
    fields = {
        **fixture("full").fields,
        "compressedBytes": len(payload),
        "decodedBytes": len(body),
        "payloadSha256": hashlib.sha256(payload).hexdigest(),
    }
    assert rejected_code(Package(json.dumps(fields).encode(), payload)) == "invalid_payload"


def test_more_offers_than_the_limit_are_refused_as_capacity() -> None:
    lines = fixture_lines("full")
    index = next(i for i, line in enumerate(lines) if record_of(line).get("observationId") == "query.count.retired")
    member = record_of(lines[index])["memberships"][0]
    lines[index] = edited(lines[index], memberships=[{**member, "token": f"t{n}"} for n in range(5)])
    with pytest.raises(ConfigRejected) as caught:
        apply(build("full", lines))
    assert (caught.value.code, caught.value.reason) == ("too_many_offers", "capacity_rejected")


def test_more_observations_than_the_limit_are_refused_as_capacity() -> None:
    package = fixture("full")
    limits = ConfigLimits(max_observations=3)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
    assert (caught.value.code, caught.value.reason) == ("too_many_observations", "capacity_rejected")


def test_too_many_observations_are_refused_before_they_cost_memory() -> None:
    record = {
        "kind": "observation",
        "incarnation": "i",
        "enabled": True,
        "stopSerial": 0,
        "baselineRevision": 1,
        "memberships": [],
    }
    lines = [json.dumps({**record, "observationId": f"o{n}"}).encode() for n in range(200_000)]
    package = build("full", lines)
    limits = ConfigLimits(max_observations=1000)
    tracemalloc.start()
    try:
        with pytest.raises(ConfigRejected) as caught:
            apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert caught.value.code == "too_many_observations"
    assert peak < 10 * 1024 * 1024, "kept the records past the limit"


def _definition_lines(count: int) -> list[bytes]:
    return [
        json.dumps(
            {"kind": "definition", "artifact": {"artifact_format": "sil-definition/1", "definition_id": f"def_{n}"}}
        ).encode()
        for n in range(count)
    ]


def test_too_many_definitions_are_refused_before_they_cost_memory() -> None:
    # Observations and offers allow 40 referenced definitions here, so a 41st can only end up orphaned.
    package = build("full", _definition_lines(200_000))
    limits = ConfigLimits(max_observations=10, max_offers=4)
    tracemalloc.start()
    try:
        with pytest.raises(ConfigRejected) as caught:
            apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert (caught.value.code, caught.value.reason) == ("too_many_definitions", "capacity_rejected")
    assert peak < 5 * 1024 * 1024, "kept the definitions past the limit"


def test_a_replacement_definition_can_arrive_before_the_old_one_is_removed() -> None:
    # At the limit, the state briefly holds both, because the limit counts only what a package adds.
    lines = fixture_lines("full")
    definition = {record_of(line).get("artifact", {}).get("definition_id"): line for line in lines}
    observation = lines[_observation_index(lines, "checkout.started")]
    old_id = "def_c83f077534a373cb63a0a91969fdce54"
    new_id = "def_cda522d4353b166cc2dee84673307b4e"
    limits = ConfigLimits(max_observations=1, max_offers=1)

    first = build("full", [definition[old_id], observation])
    held = apply_package(None, first.parsed(), first.compressed, request_started=None, limits=limits)

    member = record_of(observation)["memberships"][0]
    moved = edited(observation, memberships=[{**member, "token": "mem_new", "definitionId": new_id}])
    removal = json.dumps({"kind": "removal", "recordKind": "definition", "definitionId": old_id}).encode()
    changes = build("changes", [definition[new_id], moved, removal])
    after = apply_package(held, changes.parsed(), changes.compressed, request_started=None, limits=limits)
    assert set(after.definitions) == {new_id}


def test_more_overlays_than_the_limit_are_refused_as_capacity() -> None:
    lines = [
        json.dumps(
            {
                "kind": "overlay",
                "overlayId": f"overlay_{n}",
                "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z",
                "expiryGeneration": 1,
            }
        ).encode()
        for n in range(3)
    ]
    package = build("full", lines)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(
            None, package.parsed(), package.compressed, request_started=None, limits=ConfigLimits(max_overlays=2)
        )
    assert (caught.value.code, caught.value.reason) == ("too_many_overlays", "capacity_rejected")


def test_state_built_from_changes_cannot_outgrow_a_full_snapshot(full: ReceivedConfig) -> None:
    package = fixture("changes")
    held = sum(map(len, full.definitions.values())) + sum(map(len, full.observations.values()))
    limits = ConfigLimits(max_decoded_bytes=held + 1)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(full, package.parsed(), package.compressed, request_started=None, limits=limits)
    assert (caught.value.code, caught.value.reason) == ("too_much_retained", "capacity_rejected")


def _long_overlay_line(number: int, *, generation: int = 1) -> bytes:
    return json.dumps(
        {
            "kind": "overlay",
            "overlayId": f"overlay_{number}_" + "x" * 1000,
            "revision": 1,
            "expiresAt": "2026-11-05T06:45:00Z",
            "expiryGeneration": generation,
        }
    ).encode()


def _one_overlay_changes(number: int, base_revision: int) -> Package:
    return build(
        "changes",
        [_long_overlay_line(number)],
        base={"revision": base_revision, "artifactId": f"artifact_{base_revision}"},
        result={"revision": base_revision + 1, "artifactId": f"artifact_{base_revision + 1}"},
        head={"revision": base_revision + 1},
    )


def test_overlays_count_toward_what_changes_may_retain(full: ReceivedConfig) -> None:
    # Each package is small, but its overlay stays in memory after the payload has gone.
    held = sum(map(len, full.definitions.values())) + sum(map(len, full.observations.values()))
    limits = ConfigLimits(max_decoded_bytes=held + 2500)
    state = full
    for number in range(2):
        package = _one_overlay_changes(number, 104 + number)
        state = apply_package(state, package.parsed(), package.compressed, request_started=5000.0, limits=limits)
    package = _one_overlay_changes(2, 106)
    with pytest.raises(ConfigRejected) as caught:
        apply_package(state, package.parsed(), package.compressed, request_started=5000.0, limits=limits)
    assert (caught.value.code, caught.value.reason) == ("too_much_retained", "capacity_rejected")


def test_a_full_package_within_the_retained_limit_keeps_overlay_deadlines(full: ReceivedConfig) -> None:
    held = sum(map(len, full.definitions.values())) + sum(map(len, full.observations.values()))
    limits = ConfigLimits(max_decoded_bytes=held + 2500)
    package = _one_overlay_changes(0, 104)
    state = apply_package(full, package.parsed(), package.compressed, request_started=5000.0, limits=limits)
    # The server's snapshot still lists the overlay, at the same generation, much later.
    recovery = build(
        "full",
        [*fixture_lines("full"), _long_overlay_line(0)],
        result={"revision": 106, "artifactId": "artifact_106"},
        head={"revision": 106},
    )
    after = apply_package(state, recovery.parsed(), recovery.compressed, request_started=9000.0, limits=limits)
    assert [overlay.deadline for overlay in after.overlays.values()] == [
        overlay.deadline for overlay in state.overlays.values()
    ]


def test_a_full_package_at_the_decoded_limit_is_not_refused_for_its_overlays() -> None:
    package = build("full", [*fixture_lines("full"), *(_long_overlay_line(number) for number in range(3))])
    limits = ConfigLimits(max_decoded_bytes=package.fields["decodedBytes"])
    after = apply_package(None, package.parsed(), package.compressed, request_started=None, limits=limits)
    assert len(after.overlays) == 3


# --------------------------------------------------------------------------- record validation


def _threshold_package(threshold: bytes) -> Package:
    """The full fixture with its comparison threshold, 100, replaced."""
    lines = fixture_lines("full")
    index = next(i for i, line in enumerate(lines) if b"},100]" in line)
    lines[index] = lines[index].replace(b"},100]", b"},%s]" % threshold)
    return build("full", lines)


@pytest.mark.parametrize("threshold", [b"1e309", b"-1e309", b"9223372036854775808", b"-9223372036854775809"])
def test_numbers_the_sil_contract_refuses_are_refused(threshold: bytes) -> None:
    # The shared parser refuses them (R43), so accepting one here would disagree with the compiler.
    assert rejected_code(_threshold_package(threshold)) == "invalid_record"


@pytest.mark.parametrize("threshold", [b"9223372036854775807", b"-9223372036854775808", b"100.0", b"-0.0", b"1e308"])
def test_numbers_at_the_edge_of_the_contract_are_accepted_and_keep_their_type(threshold: bytes) -> None:
    after = apply(_threshold_package(threshold))
    written = f"{json.dumps(json.loads(threshold))}]"  # 1 and 1.0 print differently, so this checks type.
    assert any(written in json.dumps(after.definition(definition)) for definition in after.definitions)


def _observation_index(lines: list[bytes], observation_id: str) -> int:
    return next(i for i, line in enumerate(lines) if record_of(line).get("observationId") == observation_id)


@pytest.mark.parametrize(
    ("change", "code"),
    [
        pytest.param(lambda lines: lines + [lines[0]], "duplicate_record", id="duplicate_definition"),
        pytest.param(lambda lines: lines + [lines[-1]], "duplicate_record", id="duplicate_observation"),
        pytest.param(lambda lines: lines + [b'{"kind":"mystery"}'], "unknown_record", id="unknown_kind"),
        pytest.param(lambda lines: lines + [b'{"kind":"definition","kind":"overlay"}'], "invalid_record", id="dup_key"),
        pytest.param(lambda lines: lines + [b'{"kind":NaN}'], "invalid_record", id="nan"),
        pytest.param(lambda lines: lines + [b"[1,2]"], "invalid_record", id="not_an_object"),
        pytest.param(lambda lines: lines + [b"\xff\xfe"], "invalid_record", id="not_utf8"),
        pytest.param(lambda lines: lines + [b""], "invalid_record", id="empty_line"),
        pytest.param(lambda lines: lines + [b"[" * 200000], "invalid_record", id="too_deep"),
        pytest.param(lambda lines: lines[1:], "missing_reference", id="missing_definition"),
        pytest.param(
            lambda lines: lines + [b'{"kind":"removal","recordKind":"observation","observationId":"x"}'],
            "invalid_record",
            id="removal_in_a_full_package",
        ),
    ],
)
def test_a_bad_record_in_a_full_package_is_refused(change: Callable[[list[bytes]], list[bytes]], code: str) -> None:
    assert rejected_code(build("full", change(fixture_lines("full")))) == code


def test_a_definition_of_an_unsupported_format_is_refused() -> None:
    lines = fixture_lines("full")
    lines[0] = edited(lines[0], artifact={**record_of(lines[0])["artifact"], "artifact_format": "sil-definition/2"})
    assert rejected_code(build("full", lines)) == "unsupported_format"


def test_an_unsupported_descriptor_format_is_refused() -> None:
    package = fixture("full")
    wrong = json.dumps({**package.fields, "format": "struct-config/2"}).encode()
    assert rejected_code(Package(wrong, package.compressed)) == "unsupported_format"


@pytest.mark.parametrize(
    "bad",
    [
        pytest.param({"kind": "partial"}, id="unknown_kind"),
        pytest.param({"base": {"revision": 1, "artifactId": "a"}}, id="full_with_base"),
        pytest.param({"compressedBytes": -1}, id="negative_size"),
        pytest.param({"compressedBytes": True}, id="boolean_size"),
        pytest.param({"payloadSha256": "ABC"}, id="bad_hash_form"),
        pytest.param({"serverNow": "yesterday"}, id="bad_time"),
        pytest.param({"serverNow": "2026-11-05T06:30:00"}, id="time_without_zone"),
        pytest.param({"head": {"revision": 1}}, id="head_behind_result"),
        pytest.param({"result": None}, id="no_result"),
        pytest.param({"scope": "acme"}, id="scope_not_an_object"),
        pytest.param({"result": {"revision": 104, "artifactId": "a\nb"}}, id="artifact_id_with_newline"),
        pytest.param({"result": {"revision": 104, "artifactId": "日本語"}}, id="artifact_id_not_ascii"),
        pytest.param({"result": {"revision": 104, "artifactId": ".."}}, id="artifact_id_path_step"),
        pytest.param({"result": {"revision": 104, "artifactId": "a" * 65}}, id="artifact_id_too_long"),
    ],
)
def test_a_malformed_descriptor_is_refused(bad: dict[str, Any]) -> None:
    raw = json.dumps({**fixture("full").fields, **bad}).encode()
    with pytest.raises(ConfigRejected) as caught:
        parse_descriptor(raw, service=SERVICE, environment=ENVIRONMENT, limits=LIMITS)
    assert caught.value.code == "invalid_descriptor"


def test_a_changes_descriptor_whose_base_is_not_older_is_refused() -> None:
    raw = json.dumps({**fixture("changes").fields, "base": {"revision": 105, "artifactId": "a"}}).encode()
    with pytest.raises(ConfigRejected) as caught:
        parse_descriptor(raw, service=SERVICE, environment=ENVIRONMENT, limits=LIMITS)
    assert caught.value.code == "invalid_descriptor"


def test_a_descriptor_for_another_service_or_environment_is_refused() -> None:
    raw = fixture("full").descriptor
    for service, environment in (("other", ENVIRONMENT), (SERVICE, "staging")):
        with pytest.raises(ConfigRejected) as caught:
            parse_descriptor(raw, service=service, environment=environment, limits=LIMITS)
        assert caught.value.code == "wrong_scope"


def test_a_package_for_another_tenant_is_refused(full: ReceivedConfig) -> None:
    scope = {**fixture("changes").fields["scope"], "tenantId": "tenant_2"}
    package = Package(json.dumps({**fixture("changes").fields, "scope": scope}).encode(), fixture("changes").compressed)
    assert rejected_code(package, full) == "wrong_scope"


def test_a_changes_package_from_another_incarnation_is_refused(full: ReceivedConfig) -> None:
    scope = {**fixture("changes").fields["scope"], "incarnation": "scope_inc_2"}
    package = Package(json.dumps({**fixture("changes").fields, "scope": scope}).encode(), fixture("changes").compressed)
    assert rejected_code(package, full) == "wrong_scope"


def test_a_recreated_scope_replaces_the_state_even_at_a_lower_revision(full: ReceivedConfig) -> None:
    scope = {**fixture("full").fields["scope"], "incarnation": "scope_inc_2"}
    lines = fixture_lines("full")
    package = build("full", lines, scope=scope, result={"revision": 1, "artifactId": "artifact_1"}, head={"revision": 1})
    after = apply(package, full)
    assert (after.revision, after.scope.incarnation) == (1, "scope_inc_2")


def test_an_older_package_is_stale(full: ReceivedConfig) -> None:
    newer = apply(fixture("changes"), full)
    assert rejected_code(fixture("full"), newer) == "stale_response"


def test_the_same_artifact_needs_no_download(full: ReceivedConfig) -> None:
    assert needs_download(full, fixture("full").parsed()) is False


def test_a_full_snapshot_can_share_a_revision_under_its_own_artifact_id(full: ReceivedConfig) -> None:
    # A changes row has its own ID, so the full snapshot at that revision can have another.
    fields = fixture("full").fields
    other = {**fields, "result": {"revision": 104, "artifactId": "artifact_other"}}
    after = apply(Package(json.dumps(other).encode(), fixture("full").compressed), full)
    assert (after.revision, after.artifact_id) == (104, "artifact_other")
    assert after.observations == full.observations


def test_a_changes_package_at_the_current_revision_is_a_base_mismatch(full: ReceivedConfig) -> None:
    package = build(
        "changes",
        [],
        base={"revision": 103, "artifactId": "artifact_103"},
        result={"revision": 104, "artifactId": "artifact_other"},
        head={"revision": 104},
    )
    assert rejected_code(package, full) == "base_mismatch"


def _next_full(lines: list[bytes]) -> Package:
    return build("full", lines, result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106})


# Identical records not being parsed a second time is the native parser's to keep now:
# ``identical_held_records_are_not_parsed_again`` in ``config_package.rs``.


def test_a_definition_id_cannot_change_content(full: ReceivedConfig) -> None:
    lines = fixture_lines("full")
    artifact = record_of(lines[0])["artifact"]
    lines[0] = edited(lines[0], artifact={**artifact, "content_digest": "sha256:" + "0" * 64})
    assert rejected_code(_next_full(lines), full) == "immutable_id_mutated"


def _event_item(line: Any, block: Any) -> Any:
    """A list item naming the record's event output; a malformed block is passed on as given."""
    outputs = record_of(line)["artifact"]["outputs"]
    event = next(output["output_id"] for output in outputs if output["action_path"] == "/emit/event")
    return {"output": event, **block} if isinstance(block, dict) else block


def test_an_encoding_beside_an_artifact_is_carried_and_never_refuses_the_snapshot(full: ReceivedConfig) -> None:
    # The server may add compact encodings BESIDE a definition's artifact, one per output. An SDK
    # holding the snapshot without them accepts the one with them, and the other way round.
    lines = fixture_lines("full")
    definition_id = record_of(lines[0])["artifact"]["definition_id"]
    block = {"id": "ab" * 32, "definition": {"version": 1, "ratio": 2.0, "count": 1, "name": "S\u00e3o"}}
    metric = {"output": "out_metric", "id": "cd" * 32, "definition": {"version": 1, "kind": "metric"}}
    lines[0] = edited(lines[0], encodings=[metric, _event_item(lines[0], block)])
    after = apply(_next_full(lines), full)
    assert after.definition(definition_id) == full.definition(definition_id)
    assert full.encoding(definition_id) is None
    # The definition comes back as the canonical text its ID is the hash of: 2.0 stays a float.
    assert after.encoding(definition_id) == {
        "id": "ab" * 32,
        "definition": '{"count":1,"name":"S\u00e3o","ratio":2.0,"version":1}',
    }
    later = build("full", fixture_lines("full"), result={"revision": 107, "artifactId": "artifact_107"}, head={"revision": 107})
    assert apply(later, after).encoding(definition_id) is None
    assert full.encoding("def_unknown") is None


@pytest.mark.parametrize(
    "block",
    ["text", 5, None, [], {}, {"id": 5, "definition": {}}, {"id": "x"}, {"id": "x", "definition": "text"},
     {"id": "x", "definition": {"lone": "\ud800"}}, {"id": "x\ud800", "definition": {}}],
)
def test_an_unusable_encoding_only_means_there_is_none(full: ReceivedConfig, block: Any) -> None:
    lines = fixture_lines("full")
    definition_id = record_of(lines[0])["artifact"]["definition_id"]
    lines[0] = edited(lines[0], encodings=[_event_item(lines[0], block)])
    after = apply(_next_full(lines), full)
    assert after.revision == 106
    assert after.encoding(definition_id) is None
    assert after.definition(definition_id) == full.definition(definition_id)


def test_a_malformed_encoding_item_leaves_the_event_its_own(full: ReceivedConfig) -> None:
    # One reader for the list: a malformed item is skipped alone, as Rust's `encoding_blocks` does.
    lines = fixture_lines("full")
    definition_id = record_of(lines[0])["artifact"]["definition_id"]
    block = {"id": "ab" * 32, "definition": {"version": 1}}
    lines[0] = edited(lines[0], encodings=[{"output": [], "id": "x", "definition": {}}, _event_item(lines[0], block)])
    after = apply(_next_full(lines), full)
    assert after.encoding(definition_id) == {"id": "ab" * 32, "definition": '{"version":1}'}
    assert list(after.event_encodings(definition_id).values()) == [after.encoding(definition_id)]


def test_an_encoding_does_not_excuse_a_changed_artifact(full: ReceivedConfig) -> None:
    lines = fixture_lines("full")
    artifact = record_of(lines[0])["artifact"]
    lines[0] = edited(
        lines[0],
        artifact={**artifact, "content_digest": "sha256:" + "0" * 64},
        encodings=[_event_item(lines[0], {"id": "ab" * 32, "definition": {"version": 1}})],
    )
    assert rejected_code(_next_full(lines), full) == "immutable_id_mutated"


def test_a_definition_id_cannot_change_a_number_type(full: ReceivedConfig) -> None:
    # 100 and 100.0 are different definitions, though Python's == calls them equal.
    lines = fixture_lines("full")
    index = next(i for i, line in enumerate(lines) if b'"gt":[{"field":"count"},100]' in line)
    lines[index] = lines[index].replace(b'"gt":[{"field":"count"},100]', b'"gt":[{"field":"count"},100.0]')
    assert rejected_code(_next_full(lines), full) == "immutable_id_mutated"


def test_a_membership_token_cannot_point_at_another_definition(full: ReceivedConfig) -> None:
    lines = fixture_lines("full")
    index = _observation_index(lines, "query.count.retired")
    member = record_of(lines[index])["memberships"][0]
    other = "def_c83f077534a373cb63a0a91969fdce54"
    lines[index] = edited(lines[index], memberships=[{**member, "definitionId": other}])
    assert rejected_code(_next_full(lines), full) == "immutable_id_mutated"


def test_a_stop_serial_cannot_go_backwards(full: ReceivedConfig) -> None:
    lines = fixture_lines("full")
    index = _observation_index(lines, "checkout.started")
    stopped = list(lines)
    stopped[index] = edited(lines[index], stopSerial=5)
    after = apply(_next_full(stopped), full)
    assert after.observation("checkout.started")["stopSerial"] == 5

    earlier = list(lines)
    earlier[index] = edited(lines[index], stopSerial=4)
    package = build("full", earlier, result={"revision": 107, "artifactId": "artifact_107"}, head={"revision": 107})
    assert rejected_code(package, after) == "stale_response"


def test_a_new_observation_incarnation_starts_its_stop_serial_again(full: ReceivedConfig) -> None:
    lines = fixture_lines("full")
    index = _observation_index(lines, "checkout.started")
    lines[index] = edited(lines[index], stopSerial=5)
    stopped = apply(_next_full(lines), full)

    lines[index] = edited(lines[index], stopSerial=0, incarnation="obs_inc_9")
    package = build("full", lines, result={"revision": 107, "artifactId": "artifact_107"}, head={"revision": 107})
    assert apply(package, stopped).observation("checkout.started")["incarnation"] == "obs_inc_9"


def _changes(lines: list[bytes]) -> Package:
    return build("changes", lines)


def test_a_removal_of_a_definition_still_in_use_is_refused(full: ReceivedConfig) -> None:
    # query.count.telemetry isn't in this package, so its use lives only in the base state.
    removal = {"kind": "removal", "recordKind": "definition", "definitionId": "def_f31e1eef20f64733a18c538073e78396"}
    assert rejected_code(_changes([json.dumps(removal).encode()]), full) == "missing_reference"


def test_a_definition_nothing_uses_is_refused(full: ReceivedConfig) -> None:
    # Removes the observation but keeps the definition only it used.
    removal = {"kind": "removal", "recordKind": "observation", "observationId": "query.count.retired"}
    assert rejected_code(_changes([json.dumps(removal).encode()]), full) == "orphan_definition"


def test_a_removal_of_something_unknown_is_refused(full: ReceivedConfig) -> None:
    for removal in (
        {"kind": "removal", "recordKind": "definition", "definitionId": "def_unknown"},
        {"kind": "removal", "recordKind": "observation", "observationId": "unknown"},
    ):
        assert rejected_code(_changes([json.dumps(removal).encode()]), full) == "missing_reference"


def test_a_removal_of_an_unknown_kind_is_refused(full: ReceivedConfig) -> None:
    removal = {"kind": "removal", "recordKind": "overlay", "overlayId": "x"}
    assert rejected_code(_changes([json.dumps(removal).encode()]), full) == "unknown_record"


def test_an_observation_owned_by_an_unknown_overlay_is_refused(full: ReceivedConfig) -> None:
    lines = [line for line in fixture_lines("changes") if record_of(line)["kind"] != "overlay"]
    assert rejected_code(_changes(lines), full) == "missing_reference"


def test_an_overlay_from_the_base_state_can_be_referenced_again(full: ReceivedConfig) -> None:
    after = apply(fixture("changes"), full)
    # Keeps one overlay-owned observation, without resending the overlay record.
    line = next(line for line in fixture_lines("changes") if record_of(line).get("observationId") == "job.debug")
    package = build(
        "changes",
        [line],
        base={"revision": 105, "artifactId": "artifact_105"},
        result={"revision": 106, "artifactId": "artifact_106"},
        head={"revision": 106},
    )
    assert apply(package, after).revision == 106


def test_a_bad_last_record_leaves_no_partial_state(full: ReceivedConfig) -> None:
    before = dict(full.observations)
    lines = fixture_lines("changes") + [b'{"kind":"mystery"}']
    assert rejected_code(_changes(lines), full) == "unknown_record"
    assert full.observations == before
    assert full.revision == 104


# --------------------------------------------------------------------------------- expiry


def _overlay_package(*, base_revision: int, expires_at: str, generation: int, server_now: str) -> Package:
    line = json.dumps(
        {
            "kind": "overlay",
            "overlayId": "overlay_query_count_01",
            "revision": 1,
            "expiresAt": expires_at,
            "expiryGeneration": generation,
        }
    ).encode()
    return build(
        "changes",
        [line],
        base={"revision": base_revision, "artifactId": f"artifact_{base_revision}"},
        result={"revision": base_revision + 1, "artifactId": f"artifact_{base_revision + 1}"},
        head={"revision": base_revision + 1},
        serverNow=server_now,
    )


def test_an_overlay_deadline_is_request_start_plus_time_remaining(full: ReceivedConfig) -> None:
    # Fixture: expires 06:45:00, serverNow 06:42:00.
    after = apply(fixture("changes"), full, started=5000.0)
    assert after.overlays["overlay_query_count_01"].deadline == 5000.0 + 180.0


def test_repeated_delivery_of_a_generation_cannot_extend_its_deadline(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    # The same expiry generation, seen much later, with the same time left on the server's clock.
    package = _overlay_package(
        base_revision=105, expires_at="2026-11-05T06:45:00Z", generation=1, server_now="2026-11-05T06:42:00Z"
    )
    second = apply(package, first, started=9000.0)
    assert second.overlays["overlay_query_count_01"].deadline == 5180.0


def test_a_generation_arriving_with_less_time_left_moves_the_deadline_earlier(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    package = _overlay_package(
        base_revision=105, expires_at="2026-11-05T06:45:00Z", generation=1, server_now="2026-11-05T06:44:50Z"
    )
    assert apply(package, first, started=5001.0).overlays["overlay_query_count_01"].deadline == 5011.0


def test_a_new_generation_sets_a_new_deadline(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    package = _overlay_package(
        base_revision=105, expires_at="2026-11-05T07:00:00Z", generation=2, server_now="2026-11-05T06:50:00Z"
    )
    assert apply(package, first, started=5600.0).overlays["overlay_query_count_01"].deadline == 6200.0


def test_an_older_generation_is_stale(full: ReceivedConfig) -> None:
    newer = apply(
        _overlay_package(
            base_revision=104, expires_at="2026-11-05T07:00:00Z", generation=2, server_now="2026-11-05T06:50:00Z"
        ),
        full,
    )
    package = _overlay_package(
        base_revision=105, expires_at="2026-11-05T07:00:00Z", generation=1, server_now="2026-11-05T06:50:00Z"
    )
    assert rejected_code(package, newer) == "stale_response"


def test_an_overlay_already_past_its_time_is_due_immediately(full: ReceivedConfig) -> None:
    package = _overlay_package(
        base_revision=104, expires_at="2026-11-05T06:00:00Z", generation=1, server_now="2026-11-05T06:50:00Z"
    )
    assert apply(package, full, started=5000.0).overlays["overlay_query_count_01"].deadline == 5000.0


def test_overlays_carry_over_a_package_that_does_not_mention_them(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    package = build(
        "changes",
        [],
        base={"revision": 105, "artifactId": "artifact_105"},
        result={"revision": 106, "artifactId": "artifact_106"},
        head={"revision": 106},
    )
    assert apply(package, first, started=9000.0).overlays["overlay_query_count_01"].deadline == 5180.0


def test_a_recreated_scope_starts_overlay_deadlines_again(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    lines = [line for line in fixture_lines("changes") if record_of(line)["kind"] in ("overlay",)]
    scope = {**fixture("full").fields["scope"], "incarnation": "scope_inc_2"}
    package = build(
        "full",
        lines,
        scope=scope,
        result={"revision": 1, "artifactId": "artifact_1"},
        head={"revision": 1},
        serverNow="2026-11-05T06:42:00Z",
    )
    after = apply(package, first, started=9000.0)
    assert after.overlays["overlay_query_count_01"].deadline == 9180.0
    assert after.observations == {}


def test_a_full_package_drops_overlays_it_does_not_list(full: ReceivedConfig) -> None:
    first = apply(fixture("changes"), full, started=5000.0)
    package = build(
        "full", fixture_lines("full"), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106}
    )
    assert apply(package, first).overlays == {}


def test_without_a_reliable_clock_an_overlay_has_no_deadline(full: ReceivedConfig) -> None:
    after = apply(fixture("changes"), full, started=None)
    assert after.overlays["overlay_query_count_01"].deadline is None


def test_the_clock_counts_on_supported_platforms() -> None:
    clock = suspend_aware_clock()
    if clock is None:
        pytest.skip("no suspend-aware clock on this platform")
    first = clock()
    assert clock() >= first


def test_no_clock_is_reported_where_the_platform_has_none(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("sys.platform", "win32")
    assert suspend_aware_clock() is None


def test_a_clock_the_sandbox_refuses_counts_as_no_clock(monkeypatch: pytest.MonkeyPatch) -> None:
    if suspend_aware_clock() is None:
        pytest.skip("no suspend-aware clock on this platform")

    def refuse(_: int) -> float:
        raise OSError("not permitted")

    monkeypatch.setattr(time, "clock_gettime", refuse)
    assert suspend_aware_clock() is None


# ----------------------------------------------------------------------- the local fake server


@dataclass
class Seen:
    path: str
    query: dict[str, list[str]]
    headers: dict[str, str]
    connection: int


# A status, headers and a body. An iterable body is sent piece by piece with the headers given.
Answer = tuple[int, dict[str, str], Union[bytes, Iterable[bytes]]]


@dataclass
class FakeServer:
    """A real HTTP server. ``respond`` decides each answer, ``requests`` records each request."""

    url: str
    respond: Callable[[Seen], Answer]
    requests: list[Seen] = field(default_factory=list)
    connections: set[int] = field(default_factory=set)

    def config_requests(self) -> list[Seen]:
        return [seen for seen in self.requests if seen.path.endswith("/runtime/config")]

    def artifact_requests(self) -> list[Seen]:
        return [seen for seen in self.requests if "/runtime/artifacts/" in seen.path]


@pytest.fixture
def server() -> Iterator[FakeServer]:
    fake: FakeServer

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"  # Keep-alive, as the real API serves.

        def do_GET(self) -> None:  # noqa: N802 - the name http.server looks up
            parts = urlsplit(self.path)
            seen = Seen(parts.path, parse_qs(parts.query), dict(self.headers.items()), id(self.connection))
            fake.requests.append(seen)
            fake.connections.add(seen.connection)
            status, headers, body = fake.respond(seen)
            self.send_response(status)
            for name, value in headers.items():
                self.send_header(name, value)
            if status != 304 and isinstance(body, bytes):
                self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if status == 304:
                return
            for piece in [body] if isinstance(body, bytes) else body:
                self.wfile.write(piece)
                self.wfile.flush()

        def log_message(self, *_: Any) -> None:
            pass

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    httpd.daemon_threads = True
    httpd.handle_error = lambda *_: None  # type: ignore[method-assign]  # Tests drop connections on purpose.
    fake = FakeServer(f"http://127.0.0.1:{httpd.server_address[1]}", lambda _: (500, {}, b""))
    thread = threading.Thread(target=httpd.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
    thread.start()
    yield fake
    httpd.shutdown()
    httpd.server_close()
    thread.join(5)


def serve(*revisions: Package, health_detail: bool = False) -> Callable[[Seen], Answer]:
    """Answer like the planned route: each poll moves to the next package a client can apply."""
    by_artifact = {pkg.fields["result"]["artifactId"]: pkg for pkg in revisions}
    latest = revisions[-1].fields["result"]["artifactId"]
    headers = {"X-Struct-Health-Detail": "1"} if health_detail else {}

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            if seen.headers.get("If-None-Match") == f'"{latest}"':
                return 304, {"ETag": f'"{latest}"', **headers}, b""
            base = seen.headers.get(BASE_ARTIFACT_HEADER)
            for pkg in revisions:
                pkg_base = pkg.fields["base"]
                if (pkg_base is None and base is None) or (pkg_base is not None and pkg_base["artifactId"] == base):
                    result = pkg.fields["result"]["artifactId"]
                    return 200, {"ETag": f'"{result}"', "Content-Type": "application/json", **headers}, pkg.descriptor
            return 500, {}, b""
        artifact = seen.path.rsplit("/", 1)[1]
        return 200, {"Content-Type": "application/gzip"}, by_artifact[artifact].compressed

    return respond


def client_for(server: FakeServer, **kwargs: Any) -> ObservationConfigClient:
    settings: dict[str, Any] = {
        "api_url": server.url,
        "api_key": KEY,
        "service": SERVICE,
        "environment": ENVIRONMENT,
        "clock": lambda: 7000.0,
        "rng": random.Random(7),
        **kwargs,
    }
    return ObservationConfigClient(**settings)


def wait_for(condition: Callable[[], bool], timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "condition not met in time"
        time.sleep(0.005)


# ------------------------------------------------------------------------- polling a real server


def test_delivery_status_goes_on_config_requests_and_is_answered(server: FakeServer) -> None:
    """Rust delivery's status rides on each config request only; once the server answers, the
    owner is told, so refusals it carried are not sent again. A status that can't be read leaves
    the header out and the request still goes."""
    server.respond = serve(fixture("full"))
    client = client_for(server)
    answered: list[int] = []
    client.delivery_status = lambda: "v=1; probe=ok"
    client.delivery_answered = lambda: answered.append(1)
    client.poll_once()
    config, artifact = server.config_requests()[0], server.artifact_requests()[0]
    assert config.headers["X-Struct-Delivery"] == "v=1; probe=ok"
    assert "X-Struct-Delivery" not in artifact.headers
    assert answered == [1]

    def broken() -> str:
        raise RuntimeError("status")

    client.delivery_status = broken
    client.poll_once()
    assert "X-Struct-Delivery" not in server.config_requests()[1].headers
    assert answered == [1]  # Nothing carried, so nothing answered.
    # A request that fails is not answered: its refusals go again.
    client.delivery_status = lambda: "v=1; refused=queue_full:2"
    server.respond = lambda _: (503, {}, b"")
    client.poll_once()
    assert server.config_requests()[2].headers["X-Struct-Delivery"] == "v=1; refused=queue_full:2"
    assert answered == [1]


@pytest.mark.parametrize("supports_detail", [False, True])
def test_health_detail_requires_explicit_support_on_each_config_poll(server: FakeServer, supports_detail: bool) -> None:
    full = fixture("full")
    server.respond = serve(full, health_detail=supports_detail)
    at_install: list[bool] = []
    client = client_for(server, on_change=lambda: at_install.append(client.status.supports_health_detail))
    assert not client.status.supports_health_detail
    client.poll_once()
    assert at_install == [supports_detail]
    for reply, expected in [
        (serve(full), False), (serve(full, health_detail=True), True),
        (lambda _: (503, {"X-Struct-Health-Detail": "1"}, b""), False),
        (lambda _: (304, {"X-Struct-Health-Detail": "2"}, b""), False),
    ]:
        server.respond = reply
        client.poll_once()
        assert client.status.supports_health_detail is expected
    assert len(server.artifact_requests()) == 1


def test_a_client_applies_full_then_gets_304_then_applies_changes(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)

    client.poll_once()
    assert client.current is not None and client.current.revision == 104
    assert client.status.received_revision == 104
    assert client.status.head_revision == 104

    first = server.config_requests()[0]
    assert first.path == "/api/observations/runtime/config"
    assert first.query == {"service": [SERVICE], "environment": [ENVIRONMENT]}
    assert first.headers["Authorization"] == f"Bearer {KEY}"
    assert first.headers["User-Agent"] == f"struct-sdk-python/{sdk_version()}"
    assert "If-None-Match" not in first.headers
    assert BASE_ARTIFACT_HEADER not in first.headers
    # ddtrace leaves a request with this header untraced.
    assert first.headers["dd-otlp-export"] == "true"
    artifact = server.artifact_requests()[0]
    assert artifact.headers["dd-otlp-export"] == "true"
    assert artifact.path == "/api/observations/runtime/artifacts/artifact_104"
    assert artifact.query == {"service": [SERVICE], "environment": [ENVIRONMENT]}
    assert artifact.headers["Authorization"] == f"Bearer {KEY}"
    for seen in (first, artifact):  # the same identity on both requests
        assert seen.headers["X-Struct-Client"] == f"struct-sdk-python/{sdk_version()}"
        assert "remote-disable" in seen.headers["X-Struct-Capabilities"].split()

    client.poll_once()
    second = server.config_requests()[1]
    assert second.headers["If-None-Match"] == '"artifact_104"'
    assert second.headers[BASE_ARTIFACT_HEADER] == "artifact_104"
    assert len(server.artifact_requests()) == 1  # a 304 downloads nothing
    assert client.current.revision == 104

    server.respond = serve(fixture("full"), fixture("changes"))
    client.poll_once()
    assert client.current.revision == 105
    assert "job.debug" in client.current.observations
    assert client.current.overlays["overlay_query_count_01"].deadline == 7180.0
    changes_download = server.artifact_requests()[1]
    assert changes_download.path.endswith("/artifact_105")

    client.poll_once()
    assert server.config_requests()[-1].headers["If-None-Match"] == '"artifact_105"'
    assert client.status.reason is None


def test_polling_reuses_one_connection(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    for _ in range(5):
        client.poll_once()
    assert len(server.requests) == 6
    assert len(server.connections) == 1


def test_a_200_naming_the_current_artifact_downloads_nothing(server: FakeServer) -> None:
    full = fixture("full")
    respond = serve(full)

    def no_304(seen: Seen) -> Answer:
        status, headers, body = respond(seen)
        return (200, {"ETag": '"new-tag"'}, full.descriptor) if status == 304 else (status, headers, body)

    server.respond = no_304
    client = client_for(server)
    client.poll_once()
    held = client.current
    client.poll_once()
    assert client.current is held
    assert len(server.artifact_requests()) == 1
    client.poll_once()
    assert server.config_requests()[-1].headers["If-None-Match"] == '"new-tag"'


def test_a_server_without_etags_still_works(server: FakeServer) -> None:
    full = fixture("full")

    def respond(seen: Seen) -> Answer:
        return (200, {}, full.descriptor if seen.path.endswith("/runtime/config") else full.compressed)

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    client.poll_once()
    assert "If-None-Match" not in server.config_requests()[1].headers
    assert client.status.reason is None


@pytest.mark.parametrize(
    "etag",
    [
        pytest.param('"a"\r\n "b"', id="folded"),
        pytest.param('"a b"', id="contains_a_space"),
        pytest.param('"' + "a" * 300 + '"', id="too_long"),
    ],
)
def test_an_etag_that_cannot_be_resent_is_ignored(server: FakeServer, etag: str) -> None:
    # Keeping it would fail every later poll before a request is sent, even once the server is fixed.
    full = fixture("full")
    server.respond = lambda seen: (
        200,
        {"ETag": etag},
        full.descriptor if seen.path.endswith("/runtime/config") else full.compressed,
    )
    client = client_for(server)
    client.poll_once()
    assert client.current is not None

    client.poll_once()
    assert client.status.reason is None
    assert "If-None-Match" not in server.config_requests()[1].headers

    # Once the server sends a good one, conditional polling picks up again.
    server.respond = lambda seen: (200, {"ETag": '"good"'}, full.descriptor)
    client.poll_once()
    client.poll_once()
    assert server.config_requests()[-1].headers["If-None-Match"] == '"good"'


def test_a_weak_etag_is_resent(server: FakeServer) -> None:
    full = fixture("full")
    server.respond = lambda seen: (
        200,
        {"ETag": 'W/"artifact_104"'},
        full.descriptor if seen.path.endswith("/runtime/config") else full.compressed,
    )
    client = client_for(server)
    client.poll_once()
    client.poll_once()
    assert server.config_requests()[-1].headers["If-None-Match"] == 'W/"artifact_104"'


def test_on_received_gets_each_new_state_once(server: FakeServer) -> None:
    received: list[int] = []
    server.respond = serve(fixture("full"))
    client = client_for(server, on_received=lambda state: received.append(state.revision))
    client.poll_once()
    client.poll_once()
    server.respond = serve(fixture("full"), fixture("changes"))
    client.poll_once()
    assert received == [104, 105]


def test_a_rejected_package_keeps_the_verified_state_and_asks_for_a_full_one(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current

    changes = fixture("changes")
    tampered = Package(changes.descriptor, bytes(reversed(changes.compressed)))
    server.respond = serve(fixture("full"), tampered)
    client.poll_once()
    assert client.current is held
    assert client.status.code == "hash_mismatch"
    assert client.status.reason == "configuration_unavailable"

    client.poll_once()
    retry = server.config_requests()[-1]
    assert "If-None-Match" not in retry.headers
    assert BASE_ARTIFACT_HEADER not in retry.headers
    # The full package names what we already hold, so the ETag stays that of the verified state.
    assert client.current is held

    server.respond = serve(fixture("full"), changes)
    client.poll_once()
    resent = server.config_requests()[-1]
    assert resent.headers["If-None-Match"] == '"artifact_104"'
    assert resent.headers[BASE_ARTIFACT_HEADER] == "artifact_104"
    assert client.current is not None and client.current.revision == 105
    assert client.status.reason is None
    assert client.status.consecutive_failures == 0


@pytest.mark.parametrize(
    "bad_line",
    [
        pytest.param(json.dumps({"kind": "removal", "recordKind": "observation", "observationId": "x"}), id="missing"),
        pytest.param('{"kind":"mystery"}', id="unknown_record"),
    ],
)
def test_any_refused_changes_package_recovers_through_a_full_one(server: FakeServer, bad_line: str) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()

    bad = build("changes", [bad_line.encode()])
    good_full = build(
        "full", fixture_lines("full"), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106}
    )

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, bad.descriptor if BASE_ARTIFACT_HEADER in seen.headers else good_full.descriptor
        return 200, {}, bad.compressed if seen.path.endswith("artifact_105") else good_full.compressed

    server.respond = respond
    client.poll_once()
    assert client.current is not None and client.current.revision == 104
    client.poll_once()
    assert client.current.revision == 106
    assert client.status.reason is None


def test_a_new_incarnation_recovers_through_a_full_one(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()

    scope = {**fixture("full").fields["scope"], "incarnation": "scope_inc_2"}
    wrong = build("changes", fixture_lines("changes"), scope=scope)
    recreated = build(
        "full", fixture_lines("full"), scope=scope, result={"revision": 1, "artifactId": "artifact_1"}, head={"revision": 1}
    )

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, wrong.descriptor if BASE_ARTIFACT_HEADER in seen.headers else recreated.descriptor
        return 200, {}, recreated.compressed

    server.respond = respond
    client.poll_once()
    assert client.status.code == "wrong_scope"
    client.poll_once()
    assert client.current is not None and client.current.scope.incarnation == "scope_inc_2"


def test_a_full_snapshot_older_than_the_state_does_not_trap_the_client(server: FakeServer) -> None:
    # The client holds changes@105, and asking for a full package gets an older snapshot.
    server.respond = serve(fixture("full"), fixture("changes"))
    client = client_for(server)
    client.poll_once()
    client.poll_once()
    assert client.current is not None and client.current.revision == 105

    respond = serve(fixture("full"), fixture("changes"))
    garbage = [True]

    def respond_after_garbage(seen: Seen) -> Answer:
        if garbage:
            garbage.clear()
            return 200, {}, b"not json"
        return respond(seen)

    server.respond = respond_after_garbage
    client.poll_once()
    assert client.status.code == "invalid_record"
    client.poll_once()  # Asks for a full package, and refuses the older one it gets.
    assert client.status.code == "stale_response"
    client.poll_once()  # Goes back to asking from what it holds.
    assert server.config_requests()[-1].headers["If-None-Match"] == '"artifact_105"'
    assert client.status.reason is None
    assert client.current.revision == 105


def test_a_refused_package_is_not_downloaded_again(server: FakeServer) -> None:
    lines = fixture_lines("full") + [b'{"kind":"mystery"}']
    refused = build("full", lines)
    server.respond = lambda seen: (
        200,
        {},
        refused.descriptor if seen.path.endswith("/runtime/config") else refused.compressed,
    )
    client = client_for(server)
    for _ in range(4):
        client.poll_once()
        assert client.status.code == "unknown_record"
    assert len(server.artifact_requests()) == 1
    assert client.status.consecutive_failures == 4

    good = fixture("full")
    server.respond = lambda seen: (200, {}, good.descriptor if seen.path.endswith("/runtime/config") else good.compressed)
    client.poll_once()
    assert client.current is not None
    assert client.status.reason is None


def _serving(package: Package) -> Callable[[Seen], Answer]:
    return lambda seen: (
        200,
        {},
        package.descriptor if seen.path.endswith("/runtime/config") else package.compressed,
    )


def test_a_refusal_is_forgotten_once_the_state_changes(server: FakeServer) -> None:
    # A refusal can depend on the state it was checked against, so it must not outlive that state.
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    assert client.current is not None

    refused = build("changes", [b'{"kind":"mystery"}'])
    server.respond = _serving(refused)
    client.poll_once()
    assert client._refused is not None  # noqa: SLF001

    newer = build(
        "full", fixture_lines("full"), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106}
    )
    server.respond = _serving(newer)
    client.poll_once()
    assert client._refused is None  # noqa: SLF001
    assert client.current.revision == 106


def test_a_refusal_does_not_block_a_full_package_with_the_same_bytes(server: FakeServer) -> None:
    lines = fixture_lines("full")
    definition = {record_of(line).get("artifact", {}).get("definition_id"): line for line in lines}
    observation = lines[_observation_index(lines, "checkout.started")]
    old_definition = "def_c83f077534a373cb63a0a91969fdce54"
    new_definition = "def_cda522d4353b166cc2dee84673307b4e"
    server.respond = _serving(build("full", [definition[old_definition], observation]))
    client = client_for(server)
    client.poll_once()
    assert client.current is not None and client.current.revision == 104

    # Moves the only observation to a new definition. As changes, that orphans the old definition.
    member = record_of(observation)["memberships"][0]
    moved = edited(observation, memberships=[{**member, "token": "mem_new", "definitionId": new_definition}])
    records = [definition[new_definition], moved]
    as_changes = build("changes", records)
    server.respond = _serving(as_changes)
    client.poll_once()
    assert client.status.code == "orphan_definition"

    # The very same bytes as a full package are fine.
    as_full = {
        **fixture("full").fields,
        "result": {"revision": 106, "artifactId": "artifact_106"},
        "head": {"revision": 106},
        "compressedBytes": as_changes.fields["compressedBytes"],
        "decodedBytes": as_changes.fields["decodedBytes"],
        "payloadSha256": as_changes.fields["payloadSha256"],
    }
    server.respond = _serving(Package(json.dumps(as_full).encode(), as_changes.compressed))
    client.poll_once()
    assert client.current is not None and client.current.revision == 106
    assert client.status.reason is None


def test_a_corrected_descriptor_gets_past_a_refusal_of_the_same_bytes(server: FakeServer) -> None:
    good = fixture("full")
    wrong = {**good.fields, "decodedBytes": good.fields["decodedBytes"] + 1}
    server.respond = lambda seen: (
        200,
        {},
        json.dumps(wrong).encode() if seen.path.endswith("/runtime/config") else good.compressed,
    )
    client = client_for(server)
    client.poll_once()
    assert client.status.code == "size_mismatch"

    server.respond = _serving(good)
    client.poll_once()
    assert client.current is not None and client.current.revision == 104


def test_a_hash_mismatch_is_downloaded_again(server: FakeServer) -> None:
    # Damage in transit can pass, unlike a package that is wrong in itself.
    good = fixture("full")
    attempts = [bytes(reversed(good.compressed)), good.compressed]

    def respond(seen: Seen) -> Answer:
        return 200, {}, good.descriptor if seen.path.endswith("/runtime/config") else attempts.pop(0)

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert client.status.code == "hash_mismatch"
    client.poll_once()
    assert client.current is not None and client.current.revision == 104


def test_a_base_mismatch_recovers_through_a_full_package(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current

    wrong = build(
        "changes",
        fixture_lines("changes"),
        base={"revision": 104, "artifactId": "artifact_lost"},
    )
    newer_full = build("full", fixture_lines("full"), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106})

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            if BASE_ARTIFACT_HEADER in seen.headers:
                return 200, {"ETag": '"wrong"'}, wrong.descriptor
            return 200, {"ETag": '"artifact_106"'}, newer_full.descriptor
        return 200, {}, newer_full.compressed

    server.respond = respond
    client.poll_once()
    assert client.current is held
    assert client.status.code == "base_mismatch"
    assert len(server.artifact_requests()) == 1  # the bad package was never downloaded

    client.poll_once()
    retry = server.config_requests()[-1]
    assert BASE_ARTIFACT_HEADER not in retry.headers
    assert "If-None-Match" not in retry.headers
    assert client.current is not None and client.current.revision == 106
    assert client.status.reason is None

    client.poll_once()
    assert server.config_requests()[-1].headers[BASE_ARTIFACT_HEADER] == "artifact_106"


def test_an_artifact_longer_than_declared_is_refused(server: FakeServer) -> None:
    full = fixture("full")

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        return 200, {}, full.compressed + b"x" * (1024 * 1024)

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert client.current is None
    assert client.status.code == "size_mismatch"


def test_an_oversized_descriptor_is_refused(server: FakeServer) -> None:
    server.respond = lambda _: (200, {}, b" " * (1024 * 1024))
    client = client_for(server)
    client.poll_once()
    assert client.status.code == "invalid_descriptor"


def test_a_redirect_is_not_followed(server: FakeServer) -> None:
    server.respond = lambda _: (302, {"Location": "http://127.0.0.1:1/steal"}, b"")
    client = client_for(server)
    client.poll_once()
    assert len(server.requests) == 1
    assert client.status.code == "http_302"
    assert client.current is None


def test_an_artifact_id_that_cannot_be_sent_never_reaches_the_state(server: FakeServer) -> None:
    good = fixture("full")
    bad = {**good.fields, "result": {"revision": 104, "artifactId": "a\nb"}}
    server.respond = lambda seen: (200, {}, json.dumps(bad).encode())
    client = client_for(server)
    client.poll_once()
    assert client.current is None
    assert client.status.code == "invalid_descriptor"

    # Polling stays alive, and recovers once the server sends a good one.
    server.respond = lambda seen: (200, {}, good.descriptor if seen.path.endswith("/runtime/config") else good.compressed)
    client.poll_once()
    assert client.current is not None and client.current.revision == 104


def test_a_netrc_entry_cannot_replace_the_key(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    netrc = tmp_path / "netrc"
    netrc.write_text("default login someone password secret\n")
    netrc.chmod(0o600)
    monkeypatch.setenv("NETRC", str(netrc))
    server.respond = serve(fixture("full"))
    client_for(server).poll_once()
    assert all(seen.headers["Authorization"] == f"Bearer {KEY}" for seen in server.requests)


def test_cookies_are_not_kept(server: FakeServer) -> None:
    respond = serve(fixture("full"))

    def with_cookie(seen: Seen) -> Answer:
        status, headers, body = respond(seen)
        return status, {**headers, "Set-Cookie": f"c{len(server.requests)}=1"}, body

    server.respond = with_cookie
    client = client_for(server)
    for _ in range(4):
        client.poll_once()
    assert all("Cookie" not in seen.headers for seen in server.requests)


def test_a_ca_bundle_from_the_environment_is_used(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    # Corporate proxies rely on this. It only applies to TLS, so check what reaches the adapter.
    monkeypatch.setenv("REQUESTS_CA_BUNDLE", "/corporate/ca.pem")
    seen: dict[str, Any] = {}
    real_send = requests.adapters.HTTPAdapter.send

    def spy(self: Any, request: Any, **kwargs: Any) -> Any:
        seen.update(kwargs)
        return real_send(self, request, **kwargs)

    monkeypatch.setattr(requests.adapters.HTTPAdapter, "send", spy)
    server.respond = serve(fixture("full"))
    client_for(server).poll_once()
    assert seen["verify"] == "/corporate/ca.pem"
    assert seen["stream"] is True


# ------------------------------------------------------------------------------------- outages


def test_last_good_configuration_survives_every_kind_of_outage(server: FakeServer) -> None:
    server.respond = serve(fixture("full"), fixture("changes"))
    client = client_for(server)
    client.poll_once()
    client.poll_once()
    held = client.current
    assert held is not None and held.revision == 105

    outages: list[tuple[int, dict[str, str], bytes, str, str]] = [
        (500, {}, b"boom", "http_500", "configuration_unavailable"),
        (502, {}, b"<html>bad gateway</html>", "http_502", "configuration_unavailable"),
        (
            503,
            {},
            json.dumps({"detail": {"code": "credential_store_unavailable", "message": "later"}}).encode(),
            "credential_store_unavailable",
            "configuration_unavailable",
        ),
        (429, {}, b"", "http_429", "configuration_unavailable"),
        (401, {}, b'{"detail":"Unauthorized"}', "http_401", "configuration_forbidden"),
        (
            403,
            {},
            json.dumps({"detail": {"code": "observation_configuration_not_permitted"}}).encode(),
            "observation_configuration_not_permitted",
            "configuration_forbidden",
        ),
        (200, {}, b"not json", "invalid_record", "configuration_unavailable"),
        (200, {}, b"[]", "invalid_descriptor", "configuration_unavailable"),
    ]
    for status, headers, body, code, reason in outages:
        server.respond = lambda _, s=status, h=headers, b=body: (s, h, b)
        client.poll_once()
        assert client.current is held, code
        assert (client.status.code, client.status.reason) == (code, reason)
    assert client.status.consecutive_failures == len(outages)

    # The last outage was a refused descriptor, so the first poll back asks for a full package. This
    # server's newest full is older than the state, so one more poll settles it.
    server.respond = serve(fixture("full"), fixture("changes"))
    client.poll_once()
    client.poll_once()
    assert client.current is held
    assert client.status.reason is None
    assert client.status.consecutive_failures == 0


def test_an_artifact_that_fails_to_download_keeps_the_state(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current

    respond = serve(fixture("full"), fixture("changes"))
    server.respond = lambda seen: (503, {}, b"") if "/runtime/artifacts/" in seen.path else respond(seen)
    client.poll_once()
    assert client.current is held
    assert client.status.code == "http_503"


def test_an_unreachable_server_keeps_the_state(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current

    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        closed_port = probe.getsockname()[1]
    client._api_url = f"http://127.0.0.1:{closed_port}"  # noqa: SLF001 - the server goes away
    client.poll_once()
    assert client.current is held
    assert client.status.code == "transport_error"


@pytest.mark.parametrize("chunked", [False, True], ids=["content_length", "chunked"])
def test_a_connection_dropped_mid_download_keeps_the_state(server: FakeServer, chunked: bool) -> None:
    full = fixture("full")

    def dropped() -> Iterator[bytes]:
        yield b"10\r\n0123" if chunked else full.compressed[:10]
        raise ConnectionResetError

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        framing = {"Transfer-Encoding": "chunked"} if chunked else {"Content-Length": str(len(full.compressed))}
        return 200, {**framing, "Connection": "close"}, dropped()

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert client.current is None
    assert client.status.code == "transport_error"


def test_a_server_that_stops_answering_hits_the_read_timeout(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._READ_TIMEOUT_SECONDS", 0.05)
    release = threading.Event()

    def hang(_: Seen) -> Answer:
        release.wait(10)
        return 500, {}, b""

    server.respond = hang
    client = client_for(server)
    began = time.monotonic()
    client.poll_once()
    release.set()
    assert time.monotonic() - began < 5
    assert client.status.code == "transport_error"


def test_a_slow_drip_hits_the_download_deadline(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.2)
    full = fixture("full")
    stop = threading.Event()

    def drip() -> Iterator[bytes]:
        # Each byte arrives well inside the socket timeout, so only the deadline can end this.
        for byte in full.compressed:
            if stop.wait(0.02):
                return
            yield bytes([byte])

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        return 200, {"Content-Length": str(len(full.compressed))}, drip()

    server.respond = respond
    client = client_for(server)
    began = time.monotonic()
    client.poll_once()
    stop.set()
    assert time.monotonic() - began < 5
    assert client.current is None
    assert client.status.code == "download_too_slow"


def test_time_spent_waiting_for_headers_counts_toward_the_deadline(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.5)
    full = fixture("full")

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        time.sleep(0.8)  # Inside the socket timeout, so only the deadline can object.
        return 200, {}, full.compressed

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert len(server.artifact_requests()) == 1  # It was the artifact that ran late, not the descriptor.
    assert client.current is None
    assert client.status.code == "download_too_slow"


def test_slow_chunk_trailers_past_the_deadline_do_not_count_as_success(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.5)
    full = fixture("full")

    def chunked() -> Iterator[bytes]:
        yield b"%x\r\n%s\r\n0\r\n" % (len(full.compressed), full.compressed)
        time.sleep(0.8)  # All the data has arrived: only the end of the trailers is late.
        yield b"\r\n"

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        return 200, {"Transfer-Encoding": "chunked"}, chunked()

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert len(server.artifact_requests()) == 1
    assert client.current is None
    assert client.status.code == "download_too_slow"


def test_a_slow_304_past_the_deadline_keeps_the_configuration_and_the_etag(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    full = fixture("full")
    server.respond = serve(full)
    client = client_for(server)
    client.poll_once()
    assert client.current is not None
    held = client.current

    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.2)

    def slow_304(seen: Seen) -> Answer:
        time.sleep(0.4)
        return serve(full)(seen)

    server.respond = slow_304
    client.poll_once()
    assert client.status.code == "download_too_slow"
    assert client.current is held
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 60.0)
    client.poll_once()
    assert server.config_requests()[-1].headers["If-None-Match"] == '"artifact_104"'
    assert client.status.reason is None


def test_a_refusal_slower_than_the_deadline_keeps_its_reason_and_detail(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.2)

    def respond(_: Seen) -> Answer:
        time.sleep(0.4)
        return 403, {}, b'{"detail": {"code": "key_revoked"}}'

    server.respond = respond
    client = client_for(server)
    client.poll_once()
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "key_revoked")


def test_a_slow_overload_answer_keeps_its_retry_after(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.2)

    def respond(_: Seen) -> Answer:
        time.sleep(0.4)
        return 503, {"Retry-After": "120"}, b""

    server.respond = respond
    assert client_for(server).poll_once() >= 120


def test_an_error_body_slower_than_the_deadline_still_reports_the_status(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("struct_sdk._observations.poller._DOWNLOAD_DEADLINE_SECONDS", 0.2)
    body = b'{"detail": {"code": "key_revoked"}}'

    def drip() -> Iterator[bytes]:
        yield body[:5]
        time.sleep(0.4)
        yield body[5:]

    server.respond = lambda _: (403, {"Content-Length": str(len(body))}, drip())
    client = client_for(server)
    client.poll_once()
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "http_403")


def test_the_client_recovers_from_too_much_retained_with_a_newer_full_package(server: FakeServer) -> None:
    start = fixture("full")
    too_big = _one_overlay_changes(0, 104)
    newer = build(
        "full", fixture_lines("full"), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106}
    )
    by_artifact = {pkg.fields["result"]["artifactId"]: pkg for pkg in (start, too_big, newer)}
    fulls = [start, newer]

    def respond(seen: Seen) -> Answer:
        if not seen.path.endswith("/runtime/config"):
            return 200, {}, by_artifact[seen.path.rsplit("/", 1)[1]].compressed
        if BASE_ARTIFACT_HEADER in seen.headers:
            return 200, {}, too_big.descriptor
        return 200, {}, fulls.pop(0).descriptor

    server.respond = respond
    held = sum(len(line) for line in fixture_lines("full") if record_of(line)["kind"] != "overlay")
    client = client_for(server, limits=ConfigLimits(max_decoded_bytes=held + 500))
    client.poll_once()
    assert client.current is not None and client.current.revision == 104
    client.poll_once()
    assert client.status.code == "too_much_retained"
    assert client.current.revision == 104
    client.poll_once()
    assert BASE_ARTIFACT_HEADER not in server.config_requests()[-1].headers
    assert client.status.reason is None
    assert client.current.revision == 106


def test_failure_delays_grow_with_full_jitter_up_to_the_cap(server: FakeServer) -> None:
    server.respond = lambda _: (500, {}, b"")
    # Random returning the top of the range shows each ceiling exactly.
    rng = random.Random()
    rng.uniform = lambda low, high: high  # type: ignore[method-assign]
    client = client_for(server, rng=rng)
    assert [client.poll_once() for _ in range(6)] == [4.0, 8.0, 16.0, 30.0, 30.0, 30.0]


def test_failure_delays_are_full_jitter() -> None:
    client = ObservationConfigClient(api_url="http://127.0.0.1:1", api_key=KEY, service=SERVICE, environment=ENVIRONMENT)
    delays = [client.poll_once() for _ in range(30)]
    assert all(0.0 <= delay <= 30.0 for delay in delays)
    assert len(set(delays)) > 1


def test_healthy_delays_are_two_seconds_plus_or_minus_twenty_percent(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    delays = [client.poll_once() for _ in range(50)]
    assert all(1.6 <= delay <= 2.4 for delay in delays)
    assert max(delays) - min(delays) > 0.2


def test_retry_after_seconds_are_honored(server: FakeServer) -> None:
    server.respond = lambda _: (503, {"Retry-After": "120"}, b"")
    assert client_for(server).poll_once() == 120.0


def test_retry_after_dates_are_honored(server: FakeServer) -> None:
    when = time.strftime("%a, %d %b %Y %H:%M:%S GMT", time.gmtime(time.time() + 100))
    server.respond = lambda _: (429, {"Retry-After": when}, b"")
    assert 90.0 <= client_for(server).poll_once() <= 100.5


def test_retry_after_is_bounded_so_a_stop_can_still_arrive(server: FakeServer) -> None:
    server.respond = lambda _: (503, {"Retry-After": "99999999"}, b"")
    assert client_for(server).poll_once() == MAX_RETRY_AFTER_SECONDS


def test_a_retry_after_too_negative_for_a_float_counts_as_zero_and_keeps_the_refusal(server: FakeServer) -> None:
    body = b'{"detail": {"code": "api_key_scope_required"}}'
    server.respond = lambda _: (403, {"Retry-After": "-" + "9" * 400}, body)
    client = client_for(server)
    client.poll_once()
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "api_key_scope_required")


def test_a_retry_after_too_big_for_a_float_is_bounded(server: FakeServer) -> None:
    server.respond = lambda _: (503, {"Retry-After": "9" * 400}, b"")
    client = client_for(server)
    assert client.poll_once() == MAX_RETRY_AFTER_SECONDS
    assert client.status.code == "http_503"


def test_an_unreadable_retry_after_is_ignored(server: FakeServer) -> None:
    server.respond = lambda _: (503, {"Retry-After": "soon"}, b"")
    assert client_for(server).poll_once() <= 30.0


def test_a_success_resets_the_backoff(server: FakeServer) -> None:
    server.respond = lambda _: (500, {}, b"")
    client = client_for(server)
    for _ in range(4):
        client.poll_once()
    server.respond = serve(fixture("full"))
    assert 1.6 <= client.poll_once() <= 2.4
    server.respond = lambda _: (500, {}, b"")
    rng_ceiling = client.poll_once()
    assert rng_ceiling <= 4.0


# --------------------------------------------------------- never block startup, never throw


def test_start_returns_at_once_and_a_process_without_config_keeps_running(server: FakeServer) -> None:
    # The request only finishes once start has returned. If start waited on it, they would wait on
    # each other until the 3-second guard, and the server would record that start never returned.
    # The guard is under the client's 5-second read timeout, which would otherwise end the wait first.
    returned = threading.Event()
    seen_returned: list[bool] = []

    def hang(_: Seen) -> Answer:
        seen_returned.append(returned.wait(3))
        return 500, {}, b""

    server.respond = hang
    client = client_for(server, interval_seconds=0.001)
    try:
        client.start()
        returned.set()
        assert client.current is None
        wait_for(lambda: len(seen_returned) >= 1)
        assert seen_returned[0] is True  # Later polls follow quickly, and only the first one matters.
    finally:
        returned.set()
        client.shutdown()


def test_the_poller_is_a_daemon_thread(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=60.0)
    client.start()
    thread = client._thread  # noqa: SLF001
    assert thread is not None and thread.daemon
    client.shutdown()


def test_the_background_thread_fetches_and_keeps_polling(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    received = threading.Event()
    client = client_for(server, interval_seconds=0.001, on_received=lambda _: received.set())
    client.start()
    assert received.wait(10)
    wait_for(lambda: len(server.config_requests()) >= 3)
    assert client.status.running
    client.shutdown()
    assert not client.status.running


def _poller_threads() -> list[threading.Thread]:
    return [thread for thread in threading.enumerate() if thread.name == "struct-sdk-observation-config"]


def test_restarts_during_a_stuck_request_keep_one_thread_and_one_request(server: FakeServer) -> None:
    active = 0
    peak = 0
    lock = threading.Lock()
    release = threading.Event()
    respond = serve(fixture("full"))

    def tracked(seen: Seen) -> Answer:
        nonlocal active, peak
        with lock:
            active += 1
            peak = max(peak, active)
        release.wait(30)
        try:
            return respond(seen)
        finally:
            with lock:
                active -= 1

    server.respond = tracked
    client = client_for(server, interval_seconds=0.001)
    try:
        client.start()
        client.start()  # A second start adds nothing.
        wait_for(lambda: len(server.requests) == 1)
        for _ in range(8):
            client.shutdown(timeout_seconds=0.0)
            client.start()
            assert len(_poller_threads()) == 1
        assert client.status.running
    finally:
        release.set()
    wait_for(lambda: len(server.requests) >= 3)  # The same thread carried on polling.
    assert len(_poller_threads()) == 1
    client.shutdown(timeout_seconds=5.0)
    wait_for(lambda: not _poller_threads())
    assert peak == 1


def test_nothing_is_fetched_after_a_shutdown_during_a_stuck_request(server: FakeServer) -> None:
    release = threading.Event()
    arrived = threading.Event()
    full = fixture("full")

    def respond(seen: Seen) -> Answer:
        arrived.set()
        release.wait(30)
        return 200, {}, full.descriptor

    server.respond = respond
    client = client_for(server, interval_seconds=0.001)
    try:
        client.start()
        assert arrived.wait(10)
        for _ in range(8):
            client.shutdown(timeout_seconds=0.0)
            client.start()
        client.shutdown(timeout_seconds=0.0)
        assert len(_poller_threads()) == 1
    finally:
        release.set()
    # The stopped thread finishes its one descriptor request, and fetches no payload for it.
    wait_for(lambda: not _poller_threads())
    assert len(server.requests) == 1
    assert client.current is None


def test_a_restart_while_the_session_closes_keeps_one_thread_and_resumes_polling(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.001)
    client.start()
    wait_for(lambda: client.current is not None)
    session = client._session  # noqa: SLF001
    assert session is not None
    closing, release = threading.Event(), threading.Event()
    close = session.close

    def slow_close() -> None:
        closing.set()
        release.wait(10)
        close()

    session.close = slow_close  # type: ignore[method-assign]
    try:
        client.shutdown(timeout_seconds=0)
        assert closing.wait(10)
        began = time.monotonic()
        client.start()
        assert time.monotonic() - began < 5  # A hang guard: start must not wait for the close.
        assert len(_poller_threads()) == 1
        polled = len(server.requests)
    finally:
        release.set()
    wait_for(lambda: len(server.requests) > polled)  # The same thread picked the restart up.
    assert len(_poller_threads()) == 1
    assert client.status.running
    client.shutdown()
    wait_for(lambda: not _poller_threads())


def test_a_session_that_fails_to_close_neither_stops_polling_nor_reaches_the_host(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    escaped: list[Any] = []
    monkeypatch.setattr(threading, "excepthook", escaped.append)
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.001)
    client.start()
    wait_for(lambda: client.current is not None)
    session = client._session  # noqa: SLF001
    assert session is not None
    closing, release = threading.Event(), threading.Event()

    def failing_close() -> None:
        closing.set()
        release.wait(10)
        raise OSError(9, "Bad file descriptor")

    session.close = failing_close  # type: ignore[method-assign]
    try:
        client.shutdown(timeout_seconds=0)
        assert closing.wait(10)
        client.start()
        polled = len(server.requests)
    finally:
        release.set()
    wait_for(lambda: len(server.requests) > polled)
    assert escaped == []
    assert client._closing_session is None  # noqa: SLF001
    client.shutdown()
    wait_for(lambda: not _poller_threads())


def test_a_restart_does_not_inherit_the_old_requests_retry_after(server: FakeServer) -> None:
    release = threading.Event()
    arrived = threading.Event()
    respond = serve(fixture("full"))

    def first_stuck_then_throttled(seen: Seen) -> Answer:
        if not arrived.is_set():
            arrived.set()
            release.wait(30)
            return 429, {"Retry-After": "300"}, b""
        return respond(seen)

    server.respond = first_stuck_then_throttled
    client = client_for(server, interval_seconds=0.001)
    try:
        client.start()
        assert arrived.wait(10)
        client.shutdown(timeout_seconds=0.0)
        client.start()
    finally:
        release.set()
    # The 429 answered a request from before the restart, so it says nothing about this run.
    wait_for(lambda: client.current is not None)
    client.shutdown(timeout_seconds=5.0)


def test_a_stopped_thread_exits_closes_its_session_and_a_later_start_gets_a_new_one(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    closed: list[requests.Session] = []
    real_close = requests.Session.close

    def recording_close(self: requests.Session) -> None:
        closed.append(self)
        real_close(self)

    monkeypatch.setattr(requests.Session, "close", recording_close)
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.001)
    client.start()
    first = client._thread  # noqa: SLF001
    wait_for(lambda: client.current is not None)
    session = client._session  # noqa: SLF001
    assert session is not None
    client.shutdown(timeout_seconds=5.0)
    assert first is not None and not first.is_alive()
    assert client._thread is None  # noqa: SLF001
    assert client._session is None  # noqa: SLF001
    assert closed == [session]
    client.start()
    assert client._thread is not None and client._thread is not first  # noqa: SLF001
    client.shutdown(timeout_seconds=5.0)


def test_a_thread_that_died_is_replaced(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=60.0)
    dead = threading.Thread(target=lambda: None)
    dead.start()
    dead.join()
    client._thread = dead  # noqa: SLF001
    client.start()
    assert client._thread is not dead  # noqa: SLF001
    assert client._thread is not None and client._thread.is_alive()  # noqa: SLF001
    client.shutdown(timeout_seconds=5.0)


def test_shutdown_is_bounded_with_a_request_hung(server: FakeServer) -> None:
    release = threading.Event()

    def hang(_: Seen) -> Answer:
        release.wait(10)
        return 500, {}, b""

    server.respond = hang
    client = client_for(server, interval_seconds=0.001)
    client.start()
    wait_for(lambda: len(server.requests) == 1)
    began = time.monotonic()
    client.shutdown(timeout_seconds=0.05)
    assert time.monotonic() - began < 1.0
    release.set()


def test_a_hung_request_does_not_hold_up_process_exit(server: FakeServer, tmp_path: Path) -> None:
    release = threading.Event()
    marker = tmp_path / "request-is-hung"

    def hang(_: Seen) -> Answer:
        marker.touch()  # Tells the process its request has arrived and is now stuck here.
        release.wait(30)
        return 500, {}, b""

    server.respond = hang
    code = f"""
import os, sys, time
from struct_sdk._observations.poller import ObservationConfigClient
client = ObservationConfigClient(api_url={server.url!r}, api_key="sk-x", service="s", environment="e", interval_seconds=0.001)
client.start()
deadline = time.monotonic() + 10
while not os.path.exists({str(marker)!r}):
    if time.monotonic() > deadline:
        sys.exit(3)  # The request never got as far as the server.
    time.sleep(0.01)
"""
    try:
        began = time.monotonic()
        done = subprocess.run([sys.executable, "-c", code], timeout=20, capture_output=True, text=True)
    finally:
        release.set()
    assert done.returncode == 0, done.stderr
    assert done.stderr == ""
    assert time.monotonic() - began < 15


def test_an_answer_arriving_after_shutdown_is_dropped(server: FakeServer) -> None:
    full = fixture("full")
    arrived = threading.Event()
    release = threading.Event()

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            return 200, {}, full.descriptor
        arrived.set()
        release.wait(10)
        return 200, {}, full.compressed

    server.respond = respond
    client = client_for(server, interval_seconds=0.001)
    client.start()
    assert arrived.wait(10)
    thread = client._thread  # noqa: SLF001
    client.shutdown(timeout_seconds=0.01)
    release.set()
    assert thread is not None
    thread.join(10)
    assert client.current is None


def test_a_thread_that_cannot_start_stays_silent(
    server: FakeServer, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    def refuse(_: threading.Thread) -> None:
        raise RuntimeError("can't start new thread")

    monkeypatch.setattr(threading.Thread, "start", refuse)
    client = client_for(server)
    with caplog.at_level(logging.INFO):
        client.start()
    assert client.status.running is False
    assert (client.status.reason, client.status.code) == ("configuration_unavailable", "start_failed")
    assert caplog.records == []


def test_faults_stay_silent_and_contained(server: FakeServer, caplog: pytest.LogCaptureFixture) -> None:
    def explode(_: ReceivedConfig) -> None:
        raise ValueError("a later stage is broken")

    server.respond = serve(fixture("full"))
    client = client_for(server, on_received=explode)
    with caplog.at_level(logging.INFO):
        client.poll_once()
        assert client.current is not None  # The consumer's fault doesn't lose the state.

        server.respond = lambda _: (500, {}, b"")
        client.poll_once()

        server.respond = lambda _: (200, {}, b"not json")
        client.poll_once()
    assert caplog.records == []


def test_an_unexpected_bug_does_not_end_the_thread(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    calls = 0

    def broken(_: Any, __: int) -> None:
        nonlocal calls
        calls += 1
        raise ZeroDivisionError

    monkeypatch.setattr(ObservationConfigClient, "_fetch_and_apply", broken)
    client = client_for(server, interval_seconds=0.001)
    client.start()
    wait_for(lambda: calls >= 3 and client.status.code == "internal_error")
    assert client._thread is not None and client._thread.is_alive()  # noqa: SLF001
    client.shutdown()


def test_shutdown_without_start_and_twice_is_fine(server: FakeServer) -> None:
    client = client_for(server)
    client.shutdown()
    client.shutdown()


def test_a_client_can_start_again_after_shutdown(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.001)
    client.start()
    wait_for(lambda: client.current is not None)
    client.shutdown()
    seen = len(server.requests)
    client.start()
    wait_for(lambda: len(server.requests) > seen)
    client.shutdown()


# ------------------------------------------------------------------------- credential detection


def test_an_ingest_key_made_before_signing_never_polls(server: FakeServer) -> None:
    client = client_for(server, api_key="pk-ingest-key", interval_seconds=0.001)
    client.start()
    time.sleep(0.05)
    assert server.requests == []
    assert client.status.running is False
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "ingest_only_key")


# Public signing vectors for both generations of SDK keys.
SIGNED_INGEST_KEY = (
    "pk-v2.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.UR4PW8RH4Ue0e64RgngSor8CG-iIt3nzMyB7zNk6Ol0"
)
SIGNED_API_KEY = (
    "sk-v1.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.hha7aRkVrxhpz4hF0Vl4x4GlEeixWrGj9eDfZrlEKB8"
)


@pytest.mark.parametrize("key", [SIGNED_INGEST_KEY, SIGNED_API_KEY], ids=["signed-ingest", "signed-api"])
def test_a_signed_ingest_key_polls_with_itself_as_the_bearer(server: FakeServer, key: str) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, api_key=key, interval_seconds=0.001)
    client.start()
    wait_for(lambda: client.current is not None)
    client.shutdown()
    assert server.requests and all(
        seen.headers["Authorization"] == f"Bearer {key}" for seen in server.requests
    )
    assert can_read_configuration(key) and can_read_configuration(KEY)
    assert not can_read_configuration("pk-ingest-key")


def test_an_sk_key_without_the_scope_is_found_out_by_its_403(server: FakeServer) -> None:
    server.respond = lambda _: (
        403,
        {},
        json.dumps({"detail": {"code": "api_key_scope_required"}}).encode(),
    )
    client = client_for(server)
    client.poll_once()
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "api_key_scope_required")
    assert client.current is None


@pytest.mark.parametrize(
    "settings",
    [
        pytest.param({"api_url": None}, id="no_api_url"),
        pytest.param({"api_key": None}, id="no_key"),
        pytest.param({"service": None}, id="no_service"),
        pytest.param({"environment": None}, id="no_environment"),
    ],
)
def test_missing_settings_mean_no_polling(server: FakeServer, settings: dict[str, Any]) -> None:
    client = client_for(server, interval_seconds=0.001, **settings)
    client.start()
    time.sleep(0.02)
    assert server.requests == []
    assert (client.status.reason, client.status.code) == ("configuration_unavailable", "not_configured")


# ------------------------------------------------------------ approved-client policy


def disabled_descriptor(message: str = "struct-sdk-python/0.5.22 below minimum 0.5.23") -> bytes:
    return json.dumps(
        {
            "format": "struct-config/1",
            "kind": "disabled",
            "scope": {"tenantId": TENANT, "service": SERVICE, "environment": ENVIRONMENT},
            "reason": {"code": "client_not_approved", "message": message},
            "serverNow": "2026-11-10T22:40:00Z",
        }
    ).encode()


def serve_disabled(message: str = "struct-sdk-python/0.5.22 below minimum 0.5.23") -> Callable[[Seen], Answer]:
    """Answer like the route for a denied client: a disabled descriptor, 304 on its validator, 403 artifacts."""

    def respond(seen: Seen) -> Answer:
        if seen.path.endswith("/runtime/config"):
            if seen.headers.get("If-None-Match") == 'W/"disabled"':
                return 304, {"ETag": 'W/"disabled"'}, b""
            return 200, {"ETag": 'W/"disabled"', "Content-Type": "application/json"}, disabled_descriptor(message)
        return 403, {}, json.dumps({"detail": {"code": "client_not_approved"}}).encode()

    return respond


def test_identity_headers_describe_this_sdk_and_never_a_version_alone() -> None:
    headers = client_identity_headers()
    assert headers["X-Struct-Client"] == f"struct-sdk-python/{sdk_version()}"
    tokens = headers["X-Struct-Capabilities"].split()
    assert {"config:struct-config/1", "artifact:sil-definition/1", "package:full", "package:changes",
            "remote-disable"} <= set(tokens)
    # What this build captures: ordinary functions, coroutines, generators and async generators.
    assert {"capture:ordinary-functions", "capture:suspending-functions"} <= set(tokens)
    assert len(tokens) == len(set(tokens))
    native = headers.get("X-Struct-Native")
    assert native is None or native.startswith("struct-sdk-native/")
    # A loaded module can still report unavailable (adapter verification failed): the header then
    # carries ``module=`` while the capability token stays off, so availability is the test.
    from struct_sdk_native import capability_report

    assert ("native:cpython312" in tokens) == bool(capability_report().available)


def test_identity_omits_the_native_capability_when_the_module_loaded_but_is_unavailable(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import struct_sdk_native

    report = struct_sdk_native.capability_report()
    monkeypatch.setattr(
        struct_sdk_native,
        "capability_report",
        lambda: replace(report, available=False, package_version="0.1.13", native_version="0.1.13"),
    )
    headers = client_identity_headers()
    assert headers["X-Struct-Native"] == "struct-sdk-native/0.1.13; module=0.1.13"
    assert "native:cpython312" not in headers["X-Struct-Capabilities"].split()


def test_identity_headers_survive_a_broken_native_package(monkeypatch: pytest.MonkeyPatch) -> None:
    import struct_sdk_native

    def explode() -> Any:
        raise RuntimeError("boom")

    monkeypatch.setattr(struct_sdk_native, "capability_report", explode)

    class Raising(logging.Handler):
        def handle(self, record: logging.LogRecord) -> bool:
            raise RuntimeError("host handler")

    struct_logger = logging.getLogger("struct_sdk")
    handler = Raising(level=logging.DEBUG)
    struct_logger.addHandler(handler)
    previous = struct_logger.level
    struct_logger.setLevel(logging.DEBUG)
    try:
        headers = client_identity_headers()  # never raises: no diagnostic sits in this path either
    finally:
        struct_logger.removeHandler(handler)
        struct_logger.setLevel(previous)
    assert "X-Struct-Native" not in headers
    assert "native:cpython312" not in headers["X-Struct-Capabilities"].split()


def test_a_disabled_descriptor_withdraws_the_configuration_and_polling_goes_on(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    assert client.current is not None

    server.respond = serve_disabled()
    client.poll_once()
    assert client.current is None
    assert client.disabled is not None and client.disabled.code == "client_not_approved"
    assert client.status.disabled == "client_not_approved"
    assert client.status.reason is None  # An authenticated answer, not a failure.
    assert client.status.received_revision is None and client.status.head_revision is None
    before = client.status.successful_poll_sequence

    client.poll_once()  # Still disabled: a cheap 304 on the disabled validator, no base artifact.
    last = server.config_requests()[-1]
    assert last.headers["If-None-Match"] == 'W/"disabled"'
    assert BASE_ARTIFACT_HEADER not in last.headers
    assert client.current is None and client.disabled is not None
    assert client.status.successful_poll_sequence == before + 1


def test_a_withdrawal_commits_before_any_diagnostic_so_a_raising_host_handler_cannot_block_it(
    server: FakeServer,
) -> None:
    class Raising(logging.Handler):
        def handle(self, record: logging.LogRecord) -> bool:  # bypasses emit()'s handleError safety net
            raise RuntimeError("host handler")

    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    assert client.current is not None

    struct_logger = logging.getLogger("struct_sdk")
    handler = Raising(level=logging.DEBUG)
    struct_logger.addHandler(handler)
    previous = struct_logger.level
    struct_logger.setLevel(logging.DEBUG)
    try:
        server.respond = serve_disabled()
        client._poll_guarded(client._generation)  # the thread's entry point: it must survive too
        assert client.current is None
        assert client.disabled is not None and client.disabled.code == "client_not_approved"
        delay = client._poll_guarded(client._generation)
        assert delay > 0
        assert client.current is None and client.disabled is not None
    finally:
        struct_logger.removeHandler(handler)
        struct_logger.setLevel(previous)


def test_a_log_handler_that_raises_never_changes_what_a_poll_does(
    server: FakeServer, failing_log_handler: Callable[..., None]
) -> None:
    """With everything at DEBUG, urllib3 logs each request and Struct each poll that failed. The
    settings still arrive, stay through failures that keep their own reasons, go when withdrawn,
    and come back."""
    server.respond = serve(fixture("full"))
    client = client_for(server)
    failing_log_handler(None)
    client.poll_once()
    held = client.current
    assert held is not None

    refused = build("changes", [*fixture_lines("changes"), b'{"kind":"mystery"}'])
    for respond, code in [
        (serve(fixture("full")), None),  # Nothing new: a 304.
        (serve(fixture("full"), refused), "unknown_record"),
        (lambda _: (503, {}, b""), "http_503"),
    ]:
        server.respond = respond
        client.poll_once()
        assert (client.current, client.status.code) == (held, code)
    client._api_url = "http://127.0.0.1:9"  # nothing listens on the discard port
    client.poll_once()
    assert (client.current, client.status.code) == (held, "transport_error")
    client._api_url = server.url

    server.respond = serve_disabled()
    client.poll_once()
    assert client.current is None and client.disabled is not None

    server.respond = serve(fixture("full"))
    client.poll_once()
    assert client.current is not None and client.status.reason is None


def test_a_disabled_client_is_re_enabled_by_the_next_full_descriptor(server: FakeServer) -> None:
    server.respond = serve_disabled()
    client = client_for(server)
    client.poll_once()
    assert client.current is None and client.disabled is not None

    server.respond = serve(fixture("full"))
    client.poll_once()
    assert client.disabled is None
    assert client.current is not None and client.current.revision == 104
    assert client.status.disabled is None
    assert server.config_requests()[-1].headers.get(BASE_ARTIFACT_HEADER) is None  # a fresh start
    assert len(server.artifact_requests()) == 1


@pytest.mark.parametrize(
    "answer",
    [
        pytest.param((403, {}, json.dumps({"detail": {"code": "client_not_approved"}}).encode()), id="403"),
        pytest.param((401, {}, b""), id="401"),
        pytest.param((503, {}, b""), id="503"),
        pytest.param((200, {"Content-Type": "application/json"}, b"{not json"), id="bad_body"),
        pytest.param((200, {"Content-Type": "application/json"}, json.dumps(
            {"format": "struct-config/1", "kind": "disabled", "scope": {"tenantId": TENANT, "service": SERVICE,
             "environment": ENVIRONMENT}, "serverNow": "2026-11-10T22:40:00Z"}).encode()), id="disabled_without_reason"),
    ],
)
def test_only_an_authenticated_disabled_descriptor_withdraws_configuration(server: FakeServer, answer: Answer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current
    assert held is not None

    server.respond = lambda _: answer
    client.poll_once()
    assert client.current is held
    assert client.disabled is None
    assert client.status.reason is not None


def test_a_connection_failure_keeps_the_configuration(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current
    client._api_url = "http://127.0.0.1:9"  # nothing listens on the discard port
    client.poll_once()
    assert client.current is held and client.disabled is None
    assert client.status.reason == "configuration_unavailable"


def test_a_disabled_descriptor_for_another_scope_is_refused(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    held = client.current
    body = json.loads(disabled_descriptor())
    body["scope"]["service"] = "other"
    server.respond = lambda _: (200, {"Content-Type": "application/json"}, json.dumps(body).encode())
    client.poll_once()
    assert client.current is held and client.disabled is None
    assert client.status.code == "wrong_scope"


def test_scope_id_only_and_dual_emission_packages_poll_and_withdraw_cleanly(server: FakeServer) -> None:
    full_fields = fixture("full").fields
    full_scope_only = build(
        "full",
        fixture_lines("full"),
        scope={"scopeId": TENANT, "service": SERVICE, "environment": ENVIRONMENT, "incarnation": full_fields["scope"]["incarnation"]},
    )
    changes_dual = build(
        "changes",
        fixture_lines("changes"),
        scope={
            "scopeId": TENANT,
            "tenantId": TENANT,
            "service": SERVICE,
            "environment": ENVIRONMENT,
            "incarnation": full_fields["scope"]["incarnation"],
        },
    )
    server.respond = serve(full_scope_only, changes_dual)
    client = client_for(server)

    client.poll_once()
    assert client.current is not None
    assert client.current.revision == 104
    assert client.current.scope.scope_id == TENANT
    assert client.current.scope.tenant_id == TENANT

    client.poll_once()
    assert client.current is not None and client.current.revision == 105

    # Mismatched scopeId on full and disabled descriptors must be rejected as wrong_scope.
    other_full = build(
        "full",
        fixture_lines("full"),
        scope={"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "scope_inc_2"},
        result={"revision": 106, "artifactId": "artifact_106"},
        head={"revision": 106},
    )
    held = client.current
    server.respond = lambda _: (200, {"Content-Type": "application/json"}, other_full.descriptor)
    client.poll_once()
    assert client.current is held and client.status.code == "wrong_scope"

    other_disabled = json.dumps(
        {
            "format": "struct-config/1",
            "kind": "disabled",
            "scope": {"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT},
            "reason": {"code": "observations_turned_off", "message": "turned off"},
            "serverNow": "2026-11-10T22:40:00Z",
        }
    ).encode()
    server.respond = lambda _: (200, {"Content-Type": "application/json"}, other_disabled)
    client.poll_once()
    assert client.current is held and client.disabled is None and client.status.code == "wrong_scope"

    # Matching scopeId-only disabled descriptor withdraws configuration cleanly.
    matching_disabled = json.dumps(
        {
            "format": "struct-config/1",
            "kind": "disabled",
            "scope": {"scopeId": TENANT, "service": SERVICE, "environment": ENVIRONMENT},
            "reason": {"code": "observations_turned_off", "message": "turned off"},
            "serverNow": "2026-11-10T22:40:00Z",
        }
    ).encode()
    server.respond = lambda _: (200, {"Content-Type": "application/json"}, matching_disabled)
    client.poll_once()
    assert client.current is None
    assert client.disabled is not None
    assert client.disabled.scope_id == TENANT
    assert client.disabled.code == "observations_turned_off"


def test_a_refused_artifact_download_keeps_the_configuration_until_the_disable_arrives(server: FakeServer) -> None:
    full, changes = fixture("full"), fixture("changes")
    server.respond = serve(full)
    client = client_for(server)
    client.poll_once()
    held = client.current

    plain = serve(full, changes)

    def refuse_artifacts(seen: Seen) -> Answer:
        if "/runtime/artifacts/" in seen.path:
            return 403, {}, json.dumps({"detail": {"code": "client_not_approved"}}).encode()
        return plain(seen)

    server.respond = refuse_artifacts
    client.poll_once()
    assert client.current is held
    assert (client.status.reason, client.status.code) == ("configuration_forbidden", "client_not_approved")

    server.respond = serve_disabled()
    client.poll_once()
    assert client.current is None and client.disabled is not None


# ---------------------------------------------------------------------------- no self-tracing


def test_polling_creates_no_spans_and_sends_no_trace_context(server: FakeServer) -> None:
    exporter = InMemorySpanExporter()
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    instrumentors = (RequestsInstrumentor(), URLLib3Instrumentor())
    for instrumentor in instrumentors:
        instrumentor.instrument(tracer_provider=provider)
    try:
        server.respond = serve(fixture("full"))
        client = client_for(server)
        client.poll_once()
        client.poll_once()
        assert len(server.requests) == 3
        assert exporter.get_finished_spans() == ()
        assert all("traceparent" not in seen.headers for seen in server.requests)

        # The check is real: an ordinary request through these same libraries is traced.
        server.respond = lambda _: (200, {}, b"")
        requests.get(f"{server.url}/other", timeout=5).close()
        assert exporter.get_finished_spans() != ()
        assert "traceparent" in server.requests[-1].headers
    finally:
        for instrumentor in instrumentors:
            instrumentor.uninstrument()


def test_polling_never_goes_through_session_send(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    # Tracers that don't honor OTel suppression, such as ddtrace, patch this method.
    def traced(*_: Any, **__: Any) -> None:
        raise AssertionError("went through Session.send")

    monkeypatch.setattr(requests.Session, "send", traced)
    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    assert client.current is not None


def test_polling_suppresses_tracing_only_for_itself(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    tracer = TracerProvider().get_tracer("test")
    with tracer.start_as_current_span("host") as span:
        client_for(server).poll_once()
        assert trace.get_current_span() is span
    assert otel_context.get_value(_SUPPRESS_INSTRUMENTATION_KEY) is None


def test_a_consumer_runs_with_tracing_suppressed(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    seen: list[Any] = []
    client = client_for(server, on_received=lambda _: seen.append(otel_context.get_value(_SUPPRESS_INSTRUMENTATION_KEY)))
    client.poll_once()
    assert seen == [True]


# ------------------------------------------------------------------------------------- fork


def _wait_for_child(pid: int) -> Optional[int]:
    """The forked child's exit code, or None if it hung for 10 seconds."""
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            return os.waitstatus_to_exitcode(status)
        time.sleep(0.05)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    return None


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_child_inherits_no_polling_and_no_configuration(server: FakeServer) -> None:
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.01)
    client.start()
    wait_for(lambda: client.current is not None)

    with client._lock:  # noqa: SLF001 - and a lock held at fork time must not wedge the child
        pid = os.fork()
        if pid == 0:
            healthy = (
                client.current is None
                and client._thread is None  # noqa: SLF001
                and client.status.running is False
                and client.status.code == "started_before_fork"
                and client._lock.acquire(blocking=False)  # noqa: SLF001
            )
            os._exit(0 if healthy else 3)
    assert _wait_for_child(pid) == 0
    assert client.current is not None  # The parent is unaffected.
    assert client.status.running
    client.shutdown()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_forked_child_polls_for_itself_once_started(server: FakeServer, monkeypatch: pytest.MonkeyPatch) -> None:
    # On macOS, requests reads system proxy settings through a framework that crashes after fork.
    # Setting NO_PROXY skips that read. Every requests user has this, the OTLP exporter included.
    monkeypatch.setenv("NO_PROXY", "*")
    server.respond = serve(fixture("full"))
    client = client_for(server, interval_seconds=0.01)
    client.start()
    wait_for(lambda: client.current is not None)
    parent_session = client._session  # noqa: SLF001

    pid = os.fork()
    if pid == 0:
        client.start()
        deadline = time.monotonic() + 10
        while client.current is None and time.monotonic() < deadline:
            time.sleep(0.005)
        ok = client.current is not None and client._session is not parent_session  # noqa: SLF001
        os._exit(0 if ok and client.status.code is None else 3)
    assert _wait_for_child(pid) == 0
    client.shutdown()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_stopped_client_forking_during_a_stuck_request_is_not_reported_as_started(server: FakeServer) -> None:
    # Its thread is still finishing a request, but nobody wants it polling, so the child has no gap.
    release = threading.Event()
    arrived = threading.Event()

    def hang(_: Seen) -> Answer:
        arrived.set()
        release.wait(30)
        return 500, {}, b""

    server.respond = hang
    client = client_for(server, interval_seconds=0.001)
    try:
        client.start()
        assert arrived.wait(10)
        client.shutdown(timeout_seconds=0.0)
        pid = os.fork()
        if pid == 0:
            os._exit(0 if client.status.code is None and client._thread is None else 3)  # noqa: SLF001
        assert _wait_for_child(pid) == 0
    finally:
        release.set()
    wait_for(lambda: not _poller_threads())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_an_accepted_withdrawal_survives_a_fork_so_a_rearmed_child_never_seeds_what_it_revoked(
    server: FakeServer,
) -> None:
    from types import SimpleNamespace

    from struct_sdk._observations.runtime import ObservationRuntime

    server.respond = serve(fixture("full"))
    client = client_for(server)
    client.poll_once()
    applied = client.current
    assert applied is not None
    server.respond = serve_disabled()
    client.poll_once()
    assert client.disabled is not None
    # Forked before the parent's controller reconciled the withdrawal: its runtime still holds the
    # configuration it last applied.
    inherited = SimpleNamespace(
        _settled=(applied, None, None), _config=applied, _disabled_reported=None, client=client
    )
    pid = os.fork()
    if pid == 0:
        ok = (
            client.disabled is not None
            and client.current is None
            and ObservationRuntime._inherited_seed(inherited) is None
        )
        os._exit(0 if ok else 3)
    assert _wait_for_child(pid) == 0
    # The same parent state with no withdrawal standing seeds the child.
    inherited.client = SimpleNamespace(disabled=None)
    assert ObservationRuntime._inherited_seed(inherited) is applied
    inherited._disabled_reported = ("client_not_approved", "below minimum")
    assert ObservationRuntime._inherited_seed(inherited) is None


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_client_never_started_forks_clean(server: FakeServer) -> None:
    client = client_for(server)
    pid = os.fork()
    if pid == 0:
        os._exit(0 if client.status.code is None and client.current is None else 3)
    assert _wait_for_child(pid) == 0


_IN_A_REQUEST = """
client.poll_once()
assert client.current is not None
pools = client._session.get_adapter(URL).poolmanager.pools
connections = pools[next(iter(pools.keys()))].pool

def hold():
    # Where the polling thread is for a moment in every request: inside the pool's locks.
    with pools.lock, connections.mutex:
        held.set()
        done.wait()

threading.Thread(target=hold, daemon=True).start()
"""

_CLOSING_AT_SHUTDOWN = """
client.start()
deadline = time.monotonic() + 10
while client.current is None and time.monotonic() < deadline:
    time.sleep(0.005)
session = client._session
pools = session.get_adapter(URL).poolmanager.pools
connections = pools[next(iter(pools.keys()))].pool
close = session.close

def slow_close():
    # The polling thread closing its session on the way out, caught inside the pool's lock. Only
    # the first call waits: the child inherits this method and closes the session for itself too.
    if not held.is_set():
        with connections.mutex:
            held.set()
            done.wait()
    close()

session.close = slow_close
client.shutdown(timeout_seconds=0)
"""

# The same, but started and stopped again while the first close is still under way. A second
# thread stopped before it opened a session used to overwrite the record of the one closing.
_RESTARTED_WHILE_CLOSING = _CLOSING_AT_SHUTDOWN + """
held.wait(10)
client.start()
client.shutdown(timeout_seconds=0)
deadline = time.monotonic() + 1
while client._closing_session is session and time.monotonic() < deadline:
    time.sleep(0.01)
"""


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
@pytest.mark.parametrize(
    "moment",
    [_IN_A_REQUEST, _CLOSING_AT_SHUTDOWN, _RESTARTED_WHILE_CLOSING],
    ids=["in_a_request", "closing_at_shutdown", "restarted_while_closing"],
)
def test_a_child_forked_inside_a_requests_pool_locks_still_exits_normally(server: FakeServer, moment: str) -> None:
    # A normal exit runs urllib3's cleanup of every pool, which takes the pool's locks. Locks held by
    # a thread at the fork stay held in the child, where that thread no longer exists.
    server.respond = serve(fixture("full"))
    code = f"""
import os, sys, threading, time
from struct_sdk._observations.poller import ObservationConfigClient
URL = {server.url!r}
client = ObservationConfigClient(
    api_url=URL, api_key="sk-x", service={SERVICE!r}, environment={ENVIRONMENT!r}, interval_seconds=0.001
)
held, done = threading.Event(), threading.Event()
{moment}
if not held.wait(10):
    sys.exit(5)
pid = os.fork()
if pid == 0:
    sys.exit(0)
done.set()
deadline = time.monotonic() + 10
while time.monotonic() < deadline:
    finished, status = os.waitpid(pid, os.WNOHANG)
    if finished:
        sys.exit(os.waitstatus_to_exitcode(status))
    time.sleep(0.02)
os.kill(pid, 9)
sys.exit(7)  # The child hung on its way out.
"""
    env = {**os.environ, "NO_PROXY": "*"}  # See test_a_forked_child_polls_for_itself_once_started.
    done = subprocess.run(
        [sys.executable, "-W", "ignore::DeprecationWarning", "-c", code],
        timeout=30,
        capture_output=True,
        text=True,
        env=env,
    )
    assert done.returncode == 0, done.stderr
    assert done.stderr == ""


# ----------------------------------------------------------------- finding the API and the scope


def test_an_explicit_api_url_wins() -> None:
    env = {"STRUCT_API_URL": "https://env.example.com"}
    assert resolve_api_url("https://arg.example.com/", "https://ingest.struct.ai", env) == "https://arg.example.com"


def test_the_environment_variable_comes_next() -> None:
    env = {"STRUCT_API_URL": "https://env.example.com/"}
    assert resolve_api_url(None, "https://ingest.struct.ai", env) == "https://env.example.com"


def test_struct_ingest_means_the_struct_observability_api() -> None:
    assert resolve_api_url(None, "https://ingest.struct.ai", {}) == "https://obs-api.struct.ai"
    assert resolve_api_url(None, "https://ingest.struct.ai:443/v1", {}) == "https://obs-api.struct.ai"


def test_an_explicit_struct_api_url_is_kept() -> None:
    env = {"STRUCT_API_URL": "https://api.struct.ai"}
    assert resolve_api_url(None, "https://ingest.struct.ai", env) == "https://api.struct.ai"


def test_a_custom_ingest_endpoint_has_no_guessed_api() -> None:
    assert resolve_api_url(None, "https://collector.acme.internal", {}) is None
    assert resolve_api_url(None, "https://ingest.struct.ai.evil.example", {}) is None
    assert resolve_api_url(None, None, {}) is None
    assert resolve_api_url(None, "http://[bad", {}) is None


def test_the_scope_prefers_the_current_environment_key() -> None:
    attributes = {
        "service.name": "acme-api",
        "deployment.environment.name": "production",
        "deployment.environment": "old",
    }
    assert scope_from_resource(attributes) == ("acme-api", "production")


def test_the_scope_falls_back_to_the_deprecated_environment_key() -> None:
    assert scope_from_resource({"service.name": "acme-api", "deployment.environment": "old"}) == ("acme-api", "old")


def test_the_scope_is_empty_without_values() -> None:
    assert scope_from_resource({}) == (None, None)


def test_on_change_is_told_once_per_new_configuration_or_withdrawal(server: FakeServer) -> None:
    """So the controller starts a pass as soon as there is something to install or withdraw."""
    changes: list[int] = []
    server.respond = serve(fixture("full"))
    client = client_for(server, on_change=lambda: changes.append(1))
    client.poll_once()
    client.poll_once()  # The same configuration: nothing new.
    assert len(changes) == 1
    server.respond = serve_disabled()
    client.poll_once()
    client.poll_once()  # The same withdrawal again.
    assert len(changes) == 2
    server.respond = serve(fixture("full"))
    client.poll_once()
    assert len(changes) == 3


def test_a_failing_change_hook_keeps_the_new_configuration(server: FakeServer) -> None:
    def broken() -> None:
        raise RuntimeError("boom")

    server.respond = serve(fixture("full"))
    client = client_for(server, on_change=broken)
    client.poll_once()
    assert client.current is not None and client.current.revision == 104


def test_resolve_poll_interval_seconds_handles_param_env_clamping_and_invalid_values() -> None:
    from struct_sdk._observations.poller import (
        MAX_POLL_INTERVAL_SECONDS,
        MIN_POLL_INTERVAL_SECONDS,
        POLL_INTERVAL_ENV,
        POLL_INTERVAL_SECONDS,
        resolve_poll_interval_seconds,
    )

    assert resolve_poll_interval_seconds(None, {}) == POLL_INTERVAL_SECONDS == 2.0
    assert resolve_poll_interval_seconds(None, {POLL_INTERVAL_ENV: "12.5"}) == 12.5
    assert resolve_poll_interval_seconds(5.0, {POLL_INTERVAL_ENV: "12.5"}) == 5.0
    assert resolve_poll_interval_seconds(0.05, {}) == MIN_POLL_INTERVAL_SECONDS
    assert resolve_poll_interval_seconds(900.0, {}) == MAX_POLL_INTERVAL_SECONDS
    for bad in (0, -1.0, float("nan"), float("inf"), float("-inf"), True, False, 10**1000):
        assert resolve_poll_interval_seconds(bad, {}) == POLL_INTERVAL_SECONDS
    for bad_env in ("", "  ", "abc", "0", "-5", "nan", "inf"):
        assert resolve_poll_interval_seconds(None, {POLL_INTERVAL_ENV: bad_env}) == POLL_INTERVAL_SECONDS


def test_an_invalid_poll_interval_is_ignored_when_the_log_handler_raises_too(
    failing_log_handler: Callable[..., None]
) -> None:
    """Its DEBUG message is written while Observations start: an error there would keep them off."""
    from struct_sdk._observations.poller import POLL_INTERVAL_SECONDS, resolve_poll_interval_seconds

    failing_log_handler("struct_sdk")
    for bad in (True, "abc", 0):
        assert resolve_poll_interval_seconds(bad, {}) == POLL_INTERVAL_SECONDS  # type: ignore[arg-type]


def test_failure_backoff_ceiling_respects_long_poll_interval(server: FakeServer) -> None:
    import random

    server.respond = lambda _: (503, {}, b"{}")
    rng = random.Random(0)
    rng.uniform = lambda a, b: b  # type: ignore[method-assign]
    client = client_for(server, interval_seconds=60.0, rng=rng)
    delay = client.poll_once()
    assert delay == 60.0
