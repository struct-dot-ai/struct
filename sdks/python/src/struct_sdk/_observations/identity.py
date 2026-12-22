"""What this SDK tells the config route about itself.

The server's approved-client policy reads these on every config and artifact request. Capability
tokens name what this code implements; a version number never stands in for them.
"""

from __future__ import annotations

from importlib.metadata import PackageNotFoundError, version


CLIENT_HEADER = "X-Struct-Client"
NATIVE_HEADER = "X-Struct-Native"
CAPABILITIES_HEADER = "X-Struct-Capabilities"

CLIENT_NAME = "struct-sdk-python"
NATIVE_NAME = "struct-sdk-native"
# Protocols, artifact formats and features this poller and runtime implement.
CAPABILITIES = (
    "config:struct-config/1",
    "artifact:sil-definition/1",
    "package:full",
    "package:changes",
    "capture:ordinary-functions",
    # Boundary points and pairs on coroutines, generators and async generators.
    "capture:suspending-functions",
    "remote-disable",
)
# Sent only when the native module loaded and this interpreter can capture.
NATIVE_CAPABILITY = "native:cpython312"


def sdk_version() -> str:
    try:
        return version("struct-sdk")
    except PackageNotFoundError:
        return "unknown"


def client_identity_headers() -> dict[str, str]:
    """Never raises: a missing native package simply reports no native header or capability."""
    headers = {CLIENT_HEADER: f"{CLIENT_NAME}/{sdk_version()}"}
    capabilities = list(CAPABILITIES)
    try:
        from struct_sdk_native import capability_report

        report = capability_report()
    except Exception:  # noqa: BLE001 - identity must not fail a poll, and neither may a host log handler
        report = None
    if report is not None and report.package_version:
        native = f"{NATIVE_NAME}/{report.package_version}"
        if report.native_version:
            native += f"; module={report.native_version}"
        headers[NATIVE_HEADER] = native
        if report.available:
            capabilities.append(NATIVE_CAPABILITY)
            if getattr(report, "index_step", False):
                capabilities.append("read:index-step")
    headers[CAPABILITIES_HEADER] = " ".join(capabilities)
    return headers
