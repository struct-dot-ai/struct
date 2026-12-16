"""The physical installer imports and refuses safely on the pure fallback wheel."""

import subprocess
import sys

from struct_sdk_native.monitoring import BoundaryRequest, Installation


def test_import_is_lazy_and_fallback_install_is_silent(monkeypatch):
    from struct_sdk_native import monitoring

    def unavailable(name):
        raise ImportError("fallback wheel")

    monkeypatch.setattr(monitoring, "import_module", unavailable)
    installation = Installation()
    api = getattr(sys, "monitoring", None)
    before = [api.get_tool(tool) for tool in range(6)] if api else None
    selected = BoundaryRequest("missing", "run", (0, 0), {"enter": ()})
    assert not installation.install([selected], lambda record: None)
    assert installation.tool_id is None
    assert ([api.get_tool(tool) for tool in range(6)] if api else None) == before


def test_module_import_does_not_load_the_extension_or_server_compiler():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys, struct_sdk_native.monitoring; assert 'struct_sdk_native._native' not in sys.modules; assert 'struct_sdk_native.sil' not in sys.modules",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    assert (result.stdout, result.stderr) == ("", "")
