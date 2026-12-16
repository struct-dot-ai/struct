"""SDK code imports private OpenTelemetry modules only through the ``_otel_logs`` shim.

OpenTelemetry renames and removes its underscore-prefixed modules without notice: 1.46.0 removed
``LogExportResult`` from ``opentelemetry.sdk._logs.export`` and broke ``import struct_sdk`` on
0.5.27 and 0.5.28. Keeping every such import in one module, with a fallback for each release
shape, keeps those breaks in one place.
"""

import ast
import importlib.util
from pathlib import Path

SRC = Path(__file__).resolve().parents[1] / "src"
SHIM = SRC / "struct_sdk" / "_otel_logs.py"
IMPORTERS = {"import_module", "__import__"}


def is_private(module: str) -> bool:
    parts = module.split(".")
    return parts[0] == "opentelemetry" and any(part.startswith("_") and not part.startswith("__") for part in parts)


def is_module(name: str) -> bool:
    try:
        return importlib.util.find_spec(name) is not None
    except (ImportError, ValueError):
        return False


def from_import(module: str, names: list[str]):
    """``module`` and each underscore-prefixed name in it that is an OpenTelemetry submodule, not a constant."""
    yield module
    if module.split(".")[0] == "opentelemetry":
        yield from (f"{module}.{name}" for name in names if name.startswith("_") and is_module(f"{module}.{name}"))


def literal(node: ast.expr | None):
    return node.value if isinstance(node, ast.Constant) else None


def call_argument(call: ast.Call, position: int, keyword: str) -> ast.expr | None:
    if len(call.args) > position:
        return call.args[position]
    return next((k.value for k in call.keywords if k.arg == keyword), None)


def imported_modules(tree: ast.AST):
    """Each module an import statement or a literal import_module()/__import__() call loads, with its line."""
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                yield node.lineno, alias.name
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            for module in from_import(node.module, [alias.name for alias in node.names]):
                yield node.lineno, module
        elif isinstance(node, ast.Call):
            function = node.func
            name = function.attr if isinstance(function, ast.Attribute) else getattr(function, "id", None)
            module = literal(call_argument(node, 0, "name"))
            if name not in IMPORTERS or not isinstance(module, str):
                continue
            fromlist = call_argument(node, 3, "fromlist") if name == "__import__" else None
            names = [n for n in map(literal, getattr(fromlist, "elts", [])) if isinstance(n, str)]
            for imported in from_import(module, names):
                yield node.lineno, imported


def private_imports(path: Path) -> list[tuple[int, str]]:
    tree = ast.parse(path.read_text(), filename=str(path))
    return sorted((line, module) for line, module in imported_modules(tree) if is_private(module))


def test_only_the_shim_imports_private_opentelemetry_modules():
    found = [
        f"{path.relative_to(SRC.parent)}:{line}: {module}"
        for path in sorted(SRC.rglob("*.py"))
        if path != SHIM
        for line, module in private_imports(path)
    ]
    assert not found, (
        "Import private OpenTelemetry modules only in src/struct_sdk/_otel_logs.py, "
        "with a fallback for each release:\n" + "\n".join(found)
    )


def test_the_check_sees_each_private_import_form(tmp_path: Path):
    sample = tmp_path / "sample.py"
    sample.write_text(
        "import opentelemetry.sdk.metrics._internal\n"
        "from opentelemetry.sdk._logs.export import BatchLogRecordProcessor\n"
        "from opentelemetry import _logs\n"
        "import importlib\n"
        "importlib.import_module('opentelemetry.sdk._logs')\n"
        "from opentelemetry.context import _SUPPRESS_INSTRUMENTATION_KEY\n"
        "from opentelemetry.sdk.logs import LoggerProvider\n"
        "importlib.import_module(name='opentelemetry.sdk._events')\n"
        "__import__('opentelemetry', fromlist=['_logs', '_SUPPRESS_INSTRUMENTATION_KEY'])\n"
        "__import__('opentelemetry.context', None, None, ['_SUPPRESS_INSTRUMENTATION_KEY'])\n"
    )
    assert private_imports(sample) == [
        (1, "opentelemetry.sdk.metrics._internal"),
        (2, "opentelemetry.sdk._logs.export"),
        (3, "opentelemetry._logs"),
        (5, "opentelemetry.sdk._logs"),
        (8, "opentelemetry.sdk._events"),
        (9, "opentelemetry._logs"),
    ]
