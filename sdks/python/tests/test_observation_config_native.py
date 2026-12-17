"""The native configuration parser against the Python one it replaced.

Every case runs the same package through ``observation_config_reference`` (the old Python code) and
``config.apply_package`` (native) and expects the same state, or the same rejection code and reason.
A last test checks the native parse leaves the GIL to the host's threads.

The one rule that can't match exactly is the nesting limit: CPython's depends on its patch release
and on how deep the caller's C stack already is. Native refuses past 1,000 levels, below every
CPython 3.12's limit; these cases stay far from both edges.
"""

from __future__ import annotations

import gc
import gzip
import hashlib
import json
import os
import random
import sys
import threading
import time
from dataclasses import replace
from functools import cache
from pathlib import Path
from typing import Any, Callable, Optional, Union

import pytest

from tests import observation_config_reference as reference
from struct_sdk._observations.config import (
    ConfigLimits,
    ConfigRejected,
    Descriptor,
    ReceivedConfig,
    apply_package,
    parse_descriptor,
)

try:
    from struct_sdk_native._native import parse_config_package as _native_parser
except ImportError:
    _native_parser = None
if _native_parser is None:
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("the configuration parser requires the compiled native module")
    pytest.skip("the configuration parser requires the compiled native module", allow_module_level=True)

CONFIG = Path(__file__).resolve().parents[3] / "contracts/sil" / "config"
SERVICE = "acme-api"
ENVIRONMENT = "production"
LIMITS = ConfigLimits()
CHUNK = 64 * 1024

Outcome = Union[tuple[str, str], tuple[Any, ...]]


@cache
def _fixture_bytes(name: str, filename: str) -> bytes:
    # Reuse only the immutable inputs. Each mutation gets fresh objects and a fresh parse.
    return (CONFIG / name / filename).read_bytes()


def fields(name: str) -> dict[str, Any]:
    result: dict[str, Any] = json.loads(_fixture_bytes(name, "descriptor.json"))
    return result


def lines_of(name: str) -> list[bytes]:
    return _fixture_bytes(name, "payload.jsonl").splitlines()


def package(template: str, body: bytes, compressed: Optional[bytes] = None, **changes: Any) -> tuple[Descriptor, bytes]:
    compressed = gzip.compress(body) if compressed is None else compressed
    descriptor = {
        **fields(template),
        "compressedBytes": len(compressed),
        "decodedBytes": len(body),
        "payloadSha256": hashlib.sha256(compressed).hexdigest(),
        **changes,
    }
    raw = json.dumps(descriptor).encode()
    return parse_descriptor(raw, service=SERVICE, environment=ENVIRONMENT, limits=ConfigLimits()), compressed


def of_kind(lines: list[bytes], kind: str) -> list[bytes]:
    return [line for line in lines if json.loads(line).get("kind") == kind]


def with_overlay() -> list[bytes]:
    """The full fixture plus the changes fixture's overlay, which nothing has to use."""
    return [*lines_of("full"), *of_kind(lines_of("changes"), "overlay")]


def accepted(result: Outcome) -> bool:
    return len(result) == 7


def body_of(lines: list[bytes]) -> bytes:
    return b"".join(line + b"\n" for line in lines)


def snapshot(state: ReceivedConfig) -> tuple[Any, ...]:
    """Everything a state holds, in dict order, so order differences show too."""
    return (
        state.scope,
        state.revision,
        state.artifact_id,
        list(state.definitions.items()),
        list(state.observations.items()),
        list(state.overlays.items()),
        [(key, sorted(value)) for key, value in state._definitions_used.items()],
    )


def outcome(
    apply: Callable[..., ReceivedConfig],
    current: Optional[ReceivedConfig],
    descriptor: Descriptor,
    compressed: bytes,
    limits: ConfigLimits,
    started: Optional[float],
) -> Outcome:
    try:
        return snapshot(apply(current, descriptor, compressed, request_started=started, limits=limits))
    except ConfigRejected as rejected:
        return (rejected.code, rejected.reason)


def both(
    descriptor: Descriptor,
    compressed: bytes,
    current: Optional[ReceivedConfig] = None,
    limits: ConfigLimits = LIMITS,
    started: Optional[float] = 1000.0,
) -> Outcome:
    expected = outcome(reference.apply_package, current, descriptor, compressed, limits, started)
    actual = outcome(apply_package, current, descriptor, compressed, limits, started)
    assert actual == expected
    return actual


@pytest.fixture(scope="module")
def full() -> ReceivedConfig:
    descriptor, compressed = package("full", body_of(lines_of("full")))
    return reference.apply_package(None, descriptor, compressed, request_started=1000.0, limits=LIMITS)


def next_full(lines: list[bytes]) -> tuple[Descriptor, bytes]:
    return package("full", body_of(lines), result={"revision": 106, "artifactId": "artifact_106"}, head={"revision": 106})


def changes(lines: list[bytes]) -> tuple[Descriptor, bytes]:
    return package("changes", body_of(lines))


# ------------------------------------------------------------------------------- whole packages


def test_the_fixtures_give_the_same_state(full: ReceivedConfig) -> None:
    first = both(*package("full", body_of(lines_of("full"))))
    assert len(first) == 7, "the full fixture is refused"
    assert len(both(*changes(lines_of("changes")), current=full)) == 7
    assert len(both(*next_full(lines_of("full")), current=full)) == 7
    # Without a reliable clock, overlays carry no deadline.
    assert len(both(*package("full", body_of(lines_of("full"))), started=None)) == 7


def test_a_recreated_scope_and_a_changes_package_with_overlays_agree(full: ReceivedConfig) -> None:
    recreated = package("full", body_of(lines_of("full")), scope={**fields("full")["scope"], "incarnation": "scope_inc_9"})
    both(*recreated, current=full)
    after = reference.apply_package(full, *changes(lines_of("changes")), request_started=2000.0, limits=LIMITS)
    # A later poll of the same generation can't move a deadline later; a new generation can.
    overlay = of_kind(lines_of("changes"), "overlay")[0]
    for generation in (1, 2):
        moved = json.loads(overlay) | {"expiryGeneration": generation, "expiresAt": "2026-11-05T07:45:00Z"}
        lines = [*lines_of("full"), json.dumps(moved).encode()]
        observations = [line for line in lines_of("changes") if b'"kind":"observation"' in line]
        definitions = [line for line in lines_of("changes") if b'"kind":"removal"' not in line and b'"artifact"' in line]
        full_again = [*lines, *observations, *definitions]
        both(*next_full(full_again), current=after, started=3000.0)


# ---------------------------------------------------------------------------- record mutations

VALUES: list[Any] = [None, True, False, 0, -1, 1, 1.0, -0.0, 2**63 - 1, "", "x", [], {}, [1], {"a": 1}]


def _mutations(record: dict[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for key in record:
        out.append({k: v for k, v in record.items() if k != key})
        out.extend({**record, key: value} for value in VALUES)
    for key in ("artifact", "owner"):
        nested = record.get(key)
        if isinstance(nested, dict):
            for inner in nested:
                out.append({**record, key: {k: v for k, v in nested.items() if k != inner}})
                out.extend({**record, key: {**nested, inner: value}} for value in VALUES)
    memberships = record.get("memberships")
    if isinstance(memberships, list) and memberships:
        member = memberships[0]
        for inner in member:
            out.append({**record, "memberships": [{k: v for k, v in member.items() if k != inner}]})
            out.extend({**record, "memberships": [{**member, inner: value}]} for value in VALUES)
        out.append({**record, "memberships": [member, member]})
        out.append({**record, "memberships": [member, {**member, "token": "other"}]})
        out.append({**record, "memberships": [{**member, "token": f"t{n}"} for n in range(5)]})
        for owner in ({"kind": "baseline", "overlayId": "x"}, {"kind": "overlay"}, {"kind": "overlay", "overlayId": "nope"}):
            out.append({**record, "memberships": [{**member, "owner": owner}]})
    return out


@pytest.mark.parametrize("base", ["full", "changes"])
def test_every_field_mutation_gets_the_same_answer(base: str, full: ReceivedConfig) -> None:
    lines = lines_of(base)
    current = full if base == "changes" else None
    build = changes if base == "changes" else (lambda ls: package("full", body_of(ls)))
    seen: set[Any] = set()
    for index, line in enumerate(lines):
        for mutated in _mutations(json.loads(line)):
            edited = [*lines[:index], json.dumps(mutated).encode(), *lines[index + 1 :]]
            result = both(*build(edited), current=current)
            seen.add(result if len(result) == 2 else "accepted")
    # The mutations reach every kind of answer, not only one.
    assert {"accepted", ("invalid_record", "configuration_unavailable"), ("missing_reference", "configuration_unavailable")} <= seen


def test_mutations_against_held_state_get_the_same_answer(full: ReceivedConfig) -> None:
    lines = lines_of("full")
    for index, line in enumerate(lines):
        for mutated in _mutations(json.loads(line)):
            edited = [*lines[:index], json.dumps(mutated).encode(), *lines[index + 1 :]]
            both(*next_full(edited), current=full)


# ------------------------------------------------------------------------------- strict JSON

JSON_TEXTS = [
    "", " ", "{", "}", "[]", "{}", " {} ", "\t{}\r\n", "{,}", "[1,]", '{"a":1,}', '{"a":1,"a":2}',
    '{"a":1,"\\u0061":2}', '{"a" 1}', '[1 2]', "NaN", "Infinity", "-Infinity", "nul", "true false",
    "1e400", "-1e400", "1e-400", "9223372036854775807", "-9223372036854775808", "9223372036854775808",
    "-9223372036854775809", "123456789012345678901", "01", "1.", ".5", "1e", "1e+", "-", "-0", "-0.0",
    "1E5", "1.5e-3", '"\\u0001"', '"\x01"', '"\x7f"', '"\\x"', '"\\u12"', '"\\ud800"', '"\\udc00"',
    '"\\ud83d\\ude00"', '"\\ud800\\u0041"', '"\\ud800\\uzzzz"', '"\\/\\b\\f\\n\\r\\t\\"\\\\"', "'a'",
    "﻿{}", "{1:2}", '{"a":{"a":{"a":[null,true,false]}}}', "[" * 500 + "]" * 500,
    '{"a":' * 50 + "1" + "}" * 50,
]


@pytest.mark.parametrize("text", JSON_TEXTS, ids=range(len(JSON_TEXTS)))
def test_strict_json_matches_as_an_extra_field_and_as_a_whole_record(text: str) -> None:
    lines = with_overlay()
    overlay = len(lines) - 1  # with_overlay puts the overlay last.
    # Spliced in as an extra field: a value Python accepted must be accepted here too.
    spliced = lines[overlay][:-1] + b',"extra":' + text.encode() + b"}"
    both(*package("full", body_of([*lines[:overlay], spliced, *lines[overlay + 1 :]])))
    both(*package("full", body_of([*lines, text.encode()])))
    # Alone, as a whole payload.
    both(*package("full", body_of([text.encode()])))


def test_records_nest_at_most_1000_levels() -> None:
    """The one deliberate difference from the reference: a fixed limit below CPython's, whatever the
    stack. The record object is one level, so 999 arrays inside it make 1,000."""
    lines = with_overlay()
    for depth, refused in ((1000, False), (1001, True)):
        nested = b"[" * (depth - 1) + b"1" + b"]" * (depth - 1)
        record = lines[-1][:-1] + b',"extra":' + nested + b"}"
        descriptor, compressed = package("full", body_of([*lines[:-1], record]))
        outcome_native = outcome(apply_package, None, descriptor, compressed, LIMITS, 1000.0)
        assert accepted(outcome_native) != refused
        if refused:
            assert outcome_native == ("invalid_record", "configuration_unavailable")
        # The reference accepts both from this shallow stack.
        assert accepted(outcome(reference.apply_package, None, descriptor, compressed, LIMITS, 1000.0))
    # Far deeper, the reference's answer depends on the interpreter (3.12 and 3.13 raise
    # RecursionError; 3.14 measures the C stack and accepts), but native always refuses.
    nested = b"[" * 20_000 + b"]" * 20_000
    record = lines[-1][:-1] + b',"extra":' + nested + b"}"
    descriptor, compressed = package("full", body_of([*lines[:-1], record]))
    assert outcome(apply_package, None, descriptor, compressed, LIMITS, 1000.0) == (
        "invalid_record",
        "configuration_unavailable",
    )


def test_identifiers_with_lone_surrogates_agree() -> None:
    lines = with_overlay()
    renamed = [line.replace(b"overlay_query_count_01", b"overlay_\\ud800_01") for line in lines]
    result = both(*package("full", body_of(renamed)))
    assert len(result) == 7 and any("\ud800" in key for key, _ in result[5])


def test_random_byte_damage_gets_the_same_answer() -> None:
    rng = random.Random(7494)
    lines = lines_of("full")
    alphabet = b'{}[]",:\\0123456789-+.eEnultrfasx \t\n'
    for _ in range(1500):
        index = rng.randrange(len(lines))
        line = bytearray(lines[index])
        for _ in range(rng.randint(1, 3)):
            spot = rng.randrange(len(line))
            action = rng.randrange(3)
            if action == 0:
                line[spot] = rng.choice(alphabet)
            elif action == 1:
                del line[spot]
            else:
                line.insert(spot, rng.choice(alphabet))
        both(*package("full", body_of([*lines[:index], bytes(line), *lines[index + 1 :]])))


# --------------------------------------------------------------------------- payload and limits


def test_payload_damage_gets_the_same_answer() -> None:
    body = body_of(lines_of("full"))
    good = gzip.compress(body)
    cases: list[tuple[bytes, bytes]] = [
        (body, good[:-4]),
        (body, good + b"x"),
        (body, good + gzip.compress(b"")),
        (body, b"not gzip at all"),
        (body, good[:20] + bytes([good[20] ^ 0xFF]) + good[21:]),
        (body, good[:-8] + bytes([good[-8] ^ 1]) + good[-7:]),
        (body.rstrip(b"\n"), gzip.compress(body.rstrip(b"\n"))),
        (body + b"\n", gzip.compress(body + b"\n")),
        (body.replace(b"\n", b"\r\n"), gzip.compress(body.replace(b"\n", b"\r\n"))),
        (b"", gzip.compress(b"")),
        (b"\n", gzip.compress(b"\n")),
    ]
    for decoded, compressed in cases:
        both(*package("full", decoded, compressed))
    for delta in (-1, 1):
        descriptor, compressed = package("full", body)
        both(replace(descriptor, decoded_bytes=descriptor.decoded_bytes + delta), compressed)
    descriptor, compressed = package("full", body)
    both(replace(descriptor, payload_sha256="0" * 64), compressed)
    both(replace(descriptor, compressed_bytes=descriptor.compressed_bytes + 1), compressed)


def test_records_crossing_inflate_chunks_get_the_same_answer() -> None:
    lines = with_overlay()
    overlay = lines[-1]
    for pad in (CHUNK - 300, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 7):
        padded = overlay[:-1] + b',"pad":"' + b"p" * pad + b'"}'
        body = body_of([*lines[:-1], padded])
        assert accepted(both(*package("full", body))), "the padded package must be valid to reach the chunk paths"
        both(*package("full", body, gzip.compress(body, compresslevel=0)))
        for limit in (len(padded) - 1, len(padded), len(padded) + 1):
            both(*package("full", body), limits=ConfigLimits(max_record_bytes=limit))
    # Over the decoded limit inside a later chunk, after good records in the first.
    body = body_of([*lines, b"{}" * CHUNK])
    descriptor, compressed = package("full", body)
    both(replace(descriptor, decoded_bytes=CHUNK + 10), compressed)


@pytest.mark.parametrize(
    "limits",
    [
        ConfigLimits(max_observations=n, max_offers=o, max_overlays=v)
        for n in (0, 1, 2, 3, 5)
        for o in (0, 1, 2)
        for v in (0, 1, 2)
    ]
    + [ConfigLimits(max_decoded_bytes=n) for n in (0, 1000, 3000, 4000, 5000, 10**6)]
    + [ConfigLimits(max_record_bytes=n) for n in (0, 300, 800, 4110, 4111)],
)
def test_limits_get_the_same_answer(limits: ConfigLimits, full: ReceivedConfig) -> None:
    both(*package("full", body_of(lines_of("full"))), limits=limits)
    both(*changes(lines_of("changes")), current=full, limits=limits)
    both(*next_full(lines_of("full")), current=full, limits=limits)


@pytest.mark.parametrize(
    "expires_at",
    ["2026-11-05T06:45:00Z", "2026-11-05T06:45:00+02:00", "2026-11-05", "2026-11-05T06:45:00",
     "not a time", "", "9999-12-31T23:59:59.999999Z", "0001-01-01T00:00:00Z", "2026-W45-4T06:45Z"],
)
def test_overlay_times_and_their_place_in_the_order_agree(expires_at: str) -> None:
    lines = with_overlay()
    index = len(lines) - 1
    timed = json.loads(lines[index]) | {"expiresAt": expires_at}
    later_errors = [b"", b'{"kind":"bogus"}', json.dumps(json.loads(lines[index]) | {"expiresAt": expires_at, "overlayId": "o2", "revision": -1}).encode()]
    for later in later_errors:
        edited = [*lines[:index], json.dumps(timed).encode(), *lines[index + 1 :], *([later] if later else [])]
        both(*package("full", body_of(edited)))
        both(*package("full", body_of(edited)), started=None)
        # The same record failing after its time check (a negative revision).
        failing = json.dumps(timed | {"revision": -1}).encode()
        both(*package("full", body_of([*lines[:index], failing, *lines[index + 1 :]])))
    # An earlier failure wins over a bad time after it.
    both(*package("full", body_of([b'{"kind":"bogus"}', *lines[:index], json.dumps(timed).encode(), *lines[index + 1 :]])))


def test_removals_and_held_records_agree(full: ReceivedConfig) -> None:
    lines = lines_of("changes")
    removal = [line for line in lines if b'"kind":"removal"' in line]
    rest = [line for line in lines if b'"kind":"removal"' not in line]
    for extra in (
        b'{"kind":"removal","recordKind":"observation","observationId":"nope"}',
        b'{"kind":"removal","recordKind":"definition","definitionId":"nope"}',
        b'{"kind":"removal","recordKind":"overlay","overlayId":"x"}',
        removal[0],
    ):
        both(*changes([*rest, *removal, extra]), current=full)
        both(*changes([extra, *rest, *removal]), current=full)
    # A removal in a full package is refused, and a re-sent held observation with an older stop.
    both(*package("full", body_of([*lines_of("full"), removal[0]])))
    held = next(line for line in lines_of("full") if b'"kind":"observation"' in line)
    for change in ({"stopSerial": 0}, {"stopSerial": 99}, {"incarnation": "new"}, {"enabled": False}):
        record = json.loads(held) | change
        edited = [json.dumps(record).encode() if line == held else line for line in lines_of("full")]
        both(*next_full(edited), current=full)


def test_a_bad_overlay_time_against_later_refusals_of_every_stage(full: ReceivedConfig) -> None:
    lines = with_overlay()
    overlay = json.loads(lines[-1])
    for expires_at in ("not a time", "2026-11-05T06:45:00Z"):
        timed = [*lines[:-1], json.dumps(overlay | {"expiresAt": expires_at}).encode()]
        body = body_of(timed)
        descriptor, compressed = package("full", body)
        results = [both(descriptor, compressed)]
        for delta in (-1, 1):
            results.append(both(replace(descriptor, decoded_bytes=descriptor.decoded_bytes + delta), compressed))
        junk = compressed + b"junk"
        results.append(both(replace(descriptor, compressed_bytes=len(junk), payload_sha256=hashlib.sha256(junk).hexdigest()), junk))
        results.append(both(descriptor, compressed, limits=ConfigLimits(max_overlays=0)))
        orphan = json.dumps({"kind": "definition", "artifact": {"artifact_format": "sil-definition/1", "definition_id": "orphan"}})
        results.append(both(*package("full", body_of([*timed, orphan.encode()]))))
        assert accepted(results[0]) == (expires_at != "not a time")


def test_a_bad_record_and_a_wrong_size_in_the_same_chunk() -> None:
    lines = lines_of("full")
    bad = [*lines[:2], b'{"kind":"bogus"}', *lines[2:]]
    descriptor, compressed = package("full", body_of(bad))
    assert both(replace(descriptor, decoded_bytes=descriptor.decoded_bytes - 1), compressed)[0] == "size_mismatch"
    assert both(replace(descriptor, decoded_bytes=descriptor.decoded_bytes + 1), compressed)[0] == "unknown_record"


def test_a_held_definition_sent_again_in_another_spelling(full: ReceivedConfig) -> None:
    lines = lines_of("full")
    index = next(i for i, line in enumerate(lines) if json.loads(line)["kind"] == "definition")
    record = json.loads(lines[index])
    respelled = [
        json.dumps(record, sort_keys=True, indent=1).replace("\n", " ").encode(),
        json.dumps(dict(reversed(list(record.items())))).encode(),
        lines[index].replace(b'"artifact_format"', b'"\\u0061rtifact_format"'),
    ]
    for line in respelled:
        assert accepted(both(*next_full([*lines[:index], line, *lines[index + 1 :]]), current=full))
    # Numbers that only look alike are a different definition.
    number = next(line for line in lines if b'"gt":[{"field":"count"},100]' in line)
    at = lines.index(number)
    for old, new in ((b"100]", b"100.0]"), (b"100]", b"1e2]")):
        changed = number.replace(b'"gt":[{"field":"count"},' + old, b'"gt":[{"field":"count"},' + new)
        assert both(*next_full([*lines[:at], changed, *lines[at + 1 :]]), current=full)[0] == "immutable_id_mutated"
    held = lines[index].replace(b"}", b',"z":0.0}', 1)
    state = reference.apply_package(None, *next_full([*lines[:index], held, *lines[index + 1 :]]), request_started=None, limits=LIMITS)
    negative = held.replace(b'"z":0.0', b'"z":-0.0')
    revision = package("full", body_of([*lines[:index], negative, *lines[index + 1 :]]), result={"revision": 107, "artifactId": "artifact_107"}, head={"revision": 107})
    assert both(*revision, current=state)[0] == "immutable_id_mutated"


def test_a_changes_package_on_a_state_that_holds_overlays(full: ReceivedConfig) -> None:
    after = reference.apply_package(full, *changes(lines_of("changes")), request_started=2000.0, limits=LIMITS)
    assert after.overlays
    overlay = json.loads(of_kind(lines_of("changes"), "overlay")[0])
    later = {"revision": 106, "artifactId": "artifact_106"}
    base = {"revision": 105, "artifactId": "artifact_105"}
    for change in ({}, {"expiryGeneration": 0}, {"expiryGeneration": 2}, {"revision": 3}):
        lines = [json.dumps(overlay | change).encode()]
        result = both(*package("changes", body_of(lines), base=base, result=later, head=later), current=after, started=3000.0)
        assert accepted(result) == (change.get("expiryGeneration") != 0)
    for limits in (ConfigLimits(max_overlays=1), ConfigLimits(max_overlays=0), ConfigLimits(max_decoded_bytes=4000)):
        both(*package("changes", b"", base=base, result=later, head=later), current=after, limits=limits)


# ------------------------------------------------------------------------------------- the GIL


def _large_package(observations: int) -> tuple[Descriptor, bytes]:
    lines: list[bytes] = []
    for n in range(observations):
        definition = f"def_{n:032x}"
        lines.append(
            json.dumps(
                {
                    "kind": "definition",
                    "artifact": {
                        "artifact_format": "sil-definition/1",
                        "definition_id": definition,
                        "definition": {"target": {"module": "app.module", "symbol": f"Service.method_{n}"}, "pad": "x" * 400},
                    },
                }
            ).encode()
        )
        lines.append(
            json.dumps(
                {
                    "kind": "observation",
                    "observationId": f"obs_{n}",
                    "incarnation": "i",
                    "enabled": True,
                    "stopSerial": 0,
                    "baselineRevision": 1,
                    "memberships": [
                        {"token": "t", "retirementGeneration": 0, "definitionId": definition, "owner": {"kind": "baseline"}}
                    ],
                }
            ).encode()
        )
    return package("full", body_of(lines))


def _longest_stall(descriptor: Descriptor, compressed: bytes) -> tuple[float, float]:
    """The longest stretch another thread couldn't run during one parse, and the parse's time."""
    longest = [0.0]
    running = threading.Event()
    stop = threading.Event()

    def watch() -> None:
        last = time.perf_counter()
        running.set()
        while not stop.is_set():
            now = time.perf_counter()
            # Written only when longer: writing back every time could restore a value from before
            # the reset below.
            if now - last > longest[0]:
                longest[0] = now - last
            last = now

    interval = sys.getswitchinterval()
    sys.setswitchinterval(0.0002)  # Python code switches often, so only a held GIL makes a long stall.
    thread = threading.Thread(target=watch, daemon=True)
    thread.start()
    try:
        running.wait()
        gc.collect()
        gc.disable()  # A full collection in a large test process would be a stall of its own.
        time.sleep(0.02)  # And so is the one just run: let the other thread see it before the reset.
        longest[0] = 0.0
        began = time.perf_counter()
        state = apply_package(None, descriptor, compressed, request_started=None, limits=ConfigLimits())
        elapsed = time.perf_counter() - began
    finally:
        gc.enable()
        stop.set()
        thread.join()
        sys.setswitchinterval(interval)
    assert len(state.observations) == 10_000
    return longest[0], elapsed


def test_parsing_a_large_package_leaves_the_gil_to_other_threads() -> None:
    descriptor, compressed = _large_package(10_000)
    # Holding the GIL for the parse stalls the other thread for most of every call. A busy machine
    # can also pause that thread now and then, so the best of three attempts is what counts. This
    # is a coarse guard: it catches a held GIL, not finer pacing.
    attempts = [_longest_stall(descriptor, compressed) for _ in range(3)]
    stall, elapsed = min(attempts, key=lambda attempt: attempt[0] / attempt[1])
    assert stall < 0.25 * elapsed, f"the other thread stalled {stall * 1000:.1f} ms of a {elapsed * 1000:.0f} ms parse"
