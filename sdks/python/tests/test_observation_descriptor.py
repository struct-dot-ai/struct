"""Pure-Python tests for Observation config descriptor scopeId/tenantId resolution.

Runs in both the pure-Python and native test lanes without requiring the compiled native module.
"""

from __future__ import annotations

import http.server
import json
import threading
from datetime import datetime, timezone
from typing import Any, Callable

import pytest

from struct_sdk._observations import poller as poller_module
from struct_sdk._observations.config import (
    ConfigLimits,
    ConfigRejected,
    ConfigScope,
    Descriptor,
    Disabled,
    ReceivedConfig,
    needs_download,
    parse_config_response,
    parse_descriptor,
)
from struct_sdk._observations.poller import ObservationConfigClient

SERVICE = "acme-api"
ENVIRONMENT = "production"
LIMITS = ConfigLimits()
SERVER_NOW = "2026-11-10T22:40:00Z"


def _full_descriptor(scope: dict[str, Any], *, revision: int = 1, artifact_id: str = "art_1") -> bytes:
    return json.dumps(
        {
            "format": "struct-config/1",
            "kind": "full",
            "scope": scope,
            "base": None,
            "result": {"revision": revision, "artifactId": artifact_id},
            "head": {"revision": revision},
            "compressedBytes": 16,
            "decodedBytes": 32,
            "payloadSha256": "a" * 64,
            "serverNow": SERVER_NOW,
        }
    ).encode()


def _changes_descriptor(
    scope: dict[str, Any], *, base_rev: int = 1, base_id: str = "art_1", revision: int = 2, artifact_id: str = "art_2"
) -> bytes:
    return json.dumps(
        {
            "format": "struct-config/1",
            "kind": "changes",
            "scope": scope,
            "base": {"revision": base_rev, "artifactId": base_id},
            "result": {"revision": revision, "artifactId": artifact_id},
            "head": {"revision": revision},
            "compressedBytes": 16,
            "decodedBytes": 32,
            "payloadSha256": "b" * 64,
            "serverNow": SERVER_NOW,
        }
    ).encode()


def _disabled_descriptor(
    scope: dict[str, Any], *, code: str = "observations_turned_off", message: str = "turned off"
) -> bytes:
    return json.dumps(
        {
            "format": "struct-config/1",
            "kind": "disabled",
            "scope": scope,
            "reason": {"code": code, "message": message},
            "serverNow": SERVER_NOW,
        }
    ).encode()


def _received(scope_id: str, incarnation: str = "inc_1", revision: int = 1, artifact_id: str = "art_1") -> ReceivedConfig:
    return ReceivedConfig(
        scope=ConfigScope(scope_id, SERVICE, ENVIRONMENT, incarnation),
        revision=revision,
        artifact_id=artifact_id,
        definitions={},
        observations={},
        overlays={},
        _definitions_used={},
    )


def test_config_scope_and_disabled_keep_tenant_id_attribute_compatibility() -> None:
    scope = ConfigScope("scope_1", SERVICE, ENVIRONMENT, "inc_1")
    assert scope.scope_id == "scope_1"
    assert scope.tenant_id == "scope_1"

    disabled = Disabled("scope_1", "observations_turned_off", "turned off", datetime.now(timezone.utc))
    assert disabled.scope_id == "scope_1"
    assert disabled.tenant_id == "scope_1"


@pytest.mark.parametrize(
    ("id_fields", "expected_id"),
    [
        pytest.param({"scopeId": "open_scope_1"}, "open_scope_1", id="scope_id_only"),
        pytest.param({"tenantId": "tenant_1"}, "tenant_1", id="tenant_id_only"),
        pytest.param({"scopeId": "tenant_1", "tenantId": "tenant_1"}, "tenant_1", id="dual_equal"),
    ],
)
def test_valid_scope_identifier_forms_are_accepted_for_full_and_disabled(
    id_fields: dict[str, Any], expected_id: str
) -> None:
    full_scope = {**id_fields, "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"}
    parsed_full = parse_config_response(
        _full_descriptor(full_scope), service=SERVICE, environment=ENVIRONMENT, limits=LIMITS
    )
    assert isinstance(parsed_full, Descriptor)
    assert parsed_full.scope == ConfigScope(expected_id, SERVICE, ENVIRONMENT, "inc_1")
    assert parsed_full.scope.scope_id == expected_id
    assert parsed_full.scope.tenant_id == expected_id

    disabled_scope = {**id_fields, "service": SERVICE, "environment": ENVIRONMENT}
    parsed_disabled = parse_config_response(
        _disabled_descriptor(disabled_scope), service=SERVICE, environment=ENVIRONMENT, limits=LIMITS
    )
    assert isinstance(parsed_disabled, Disabled)
    assert parsed_disabled.scope_id == expected_id
    assert parsed_disabled.tenant_id == expected_id
    assert parsed_disabled.code == "observations_turned_off"


@pytest.mark.parametrize(
    "id_fields",
    [
        pytest.param({}, id="neither_present"),
        pytest.param({"scopeId": ""}, id="empty_scope_id"),
        pytest.param({"tenantId": ""}, id="empty_tenant_id"),
        pytest.param({"scopeId": 123}, id="non_string_scope_id"),
        pytest.param({"tenantId": None}, id="null_tenant_id"),
        pytest.param({"scopeId": "scope_a", "tenantId": "scope_b"}, id="dual_unequal"),
        pytest.param({"scopeId": "", "tenantId": "tenant_1"}, id="dual_empty_scope_id"),
        pytest.param({"scopeId": "scope_1", "tenantId": ""}, id="dual_empty_tenant_id"),
        pytest.param({"scopeId": None, "tenantId": "tenant_1"}, id="dual_null_scope_id"),
        pytest.param({"scopeId": "scope_1", "tenantId": None}, id="dual_null_tenant_id"),
        pytest.param({"scopeId": 123, "tenantId": "tenant_1"}, id="dual_non_string_scope_id"),
        pytest.param({"scopeId": "scope_1", "tenantId": 123}, id="dual_non_string_tenant_id"),
    ],
)
def test_invalid_scope_identifier_forms_are_rejected_for_full_and_disabled(id_fields: dict[str, Any]) -> None:
    full_scope = {**id_fields, "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"}
    with pytest.raises(ConfigRejected) as full_err:
        parse_descriptor(_full_descriptor(full_scope), service=SERVICE, environment=ENVIRONMENT, limits=LIMITS)
    assert full_err.value.code == "invalid_descriptor"

    disabled_scope = {**id_fields, "service": SERVICE, "environment": ENVIRONMENT}
    with pytest.raises(ConfigRejected) as disabled_err:
        parse_config_response(
            _disabled_descriptor(disabled_scope), service=SERVICE, environment=ENVIRONMENT, limits=LIMITS
        )
    assert disabled_err.value.code == "invalid_descriptor"


def test_needs_download_compares_resolved_scope_id_across_forms() -> None:
    current = _received("shared_scope")

    dual = parse_descriptor(
        _changes_descriptor(
            {"scopeId": "shared_scope", "tenantId": "shared_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"}
        ),
        service=SERVICE,
        environment=ENVIRONMENT,
        limits=LIMITS,
    )
    assert needs_download(current, dual) is True

    scope_only = parse_descriptor(
        _changes_descriptor(
            {"scopeId": "shared_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"}
        ),
        service=SERVICE,
        environment=ENVIRONMENT,
        limits=LIMITS,
    )
    assert needs_download(current, scope_only) is True

    other_full = parse_descriptor(
        _full_descriptor(
            {"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"},
            revision=2,
            artifact_id="art_2",
        ),
        service=SERVICE,
        environment=ENVIRONMENT,
        limits=LIMITS,
    )
    with pytest.raises(ConfigRejected) as full_err:
        needs_download(current, other_full)
    assert full_err.value.code == "wrong_scope"

    other_changes = parse_descriptor(
        _changes_descriptor(
            {"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"}
        ),
        service=SERVICE,
        environment=ENVIRONMENT,
        limits=LIMITS,
    )
    with pytest.raises(ConfigRejected) as changes_err:
        needs_download(current, other_changes)
    assert changes_err.value.code == "wrong_scope"


def test_poller_enforces_resolved_scope_id_across_full_changes_and_disabled(monkeypatch: pytest.MonkeyPatch) -> None:
    def _fake_apply(
        current: ReceivedConfig | None,
        descriptor: Descriptor,
        compressed: bytes,
        *,
        request_started: Any = None,
        limits: ConfigLimits = LIMITS,
    ) -> ReceivedConfig:
        assert compressed == b"x" * descriptor.compressed_bytes
        return _received(
            descriptor.scope.scope_id,
            incarnation=descriptor.scope.incarnation,
            revision=descriptor.result.revision,
            artifact_id=descriptor.result.artifact_id,
        )

    monkeypatch.setattr(poller_module, "apply_package", _fake_apply)

    respond: list[Callable[[str], tuple[int, dict[str, str], bytes]]] = []

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            status, headers, body = respond[0](self.path)
            self.send_response(status)
            for key, value in headers.items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    changes = 0

    def _on_change() -> None:
        nonlocal changes
        changes += 1

    try:
        api_url = f"http://127.0.0.1:{server.server_address[1]}"
        client = ObservationConfigClient(
            api_url=api_url,
            api_key="sk-test-key",
            service=SERVICE,
            environment=ENVIRONMENT,
            limits=LIMITS,
            on_change=_on_change,
        )

        # 1. Initial scopeId-only full descriptor (open-source server format).
        full_body = _full_descriptor(
            {"scopeId": "open_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_1"},
            revision=1,
            artifact_id="art_1",
        )
        respond[:] = [
            lambda path: (200, {"Content-Type": "application/gzip"}, b"x" * 16)
            if "/artifacts/" in path
            else (200, {"Content-Type": "application/json"}, full_body)
        ]
        client.poll_once()
        assert client.current is not None
        assert client.current.scope.scope_id == "open_scope"
        assert client.current.scope.tenant_id == "open_scope"
        assert client.current.revision == 1
        assert changes == 1

        # 2. Dual-emission changes descriptor for the same scope applies cleanly.
        dual_changes = _changes_descriptor(
            {
                "scopeId": "open_scope",
                "tenantId": "open_scope",
                "service": SERVICE,
                "environment": ENVIRONMENT,
                "incarnation": "inc_1",
            },
            base_rev=1,
            base_id="art_1",
            revision=2,
            artifact_id="art_2",
        )
        respond[:] = [
            lambda path: (200, {"Content-Type": "application/gzip"}, b"x" * 16)
            if "/artifacts/" in path
            else (200, {"Content-Type": "application/json"}, dual_changes)
        ]
        client.poll_once()
        assert client.current is not None
        assert client.current.revision == 2
        assert changes == 2

        # 3. Mismatched scopeId on full or disabled is rejected with wrong_scope and keeps current.
        held = client.current
        wrong_full = _full_descriptor(
            {"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT, "incarnation": "inc_2"},
            revision=3,
            artifact_id="art_3",
        )
        respond[:] = [lambda _path: (200, {"Content-Type": "application/json"}, wrong_full)]
        client.poll_once()
        assert client.current is held
        assert client.status.code == "wrong_scope"

        wrong_disabled = _disabled_descriptor(
            {"scopeId": "other_scope", "service": SERVICE, "environment": ENVIRONMENT}
        )
        respond[:] = [lambda _path: (200, {"Content-Type": "application/json"}, wrong_disabled)]
        client.poll_once()
        assert client.current is held
        assert client.disabled is None
        assert client.status.code == "wrong_scope"

        # 4. Matching scopeId-only disabled withdraws cleanly, and repeating it dedupes on (scope_id, code, message).
        matching_disabled = _disabled_descriptor(
            {"scopeId": "open_scope", "service": SERVICE, "environment": ENVIRONMENT}
        )
        respond[:] = [lambda _path: (200, {"Content-Type": "application/json"}, matching_disabled)]
        client.poll_once()
        assert client.current is None
        assert client.disabled is not None
        assert client.disabled.scope_id == "open_scope"
        assert client.disabled.tenant_id == "open_scope"
        assert client.disabled.code == "observations_turned_off"
        assert changes == 3

        client.poll_once()
        assert changes == 3
    finally:
        server.shutdown()
        server.server_close()
