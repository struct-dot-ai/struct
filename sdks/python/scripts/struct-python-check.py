#!/usr/bin/env python3
"""Check a Python environment for Struct SDK, native runtime and OpenTelemetry mismatches.

Run it with the application's own interpreter, for example `uv run python struct-python-check.py`
or `python struct-python-check.py` inside the container. It reads installed package metadata, which
works even when `import struct_sdk` fails, and tries that import and the native capability report
in a short-lived child process. It makes no network call and never calls `struct.init()`. Its
default output never contains the value of STRUCT_INGEST_KEY (only its kind), a payload, a file path
or an error's own text: errors are reported as their type, a fixed category and fields the checker
parses itself (a module name, an errno). It does contain installed package names and versions as
their metadata records them (local labels included) and the service name and environment, so review
the whole output before sharing it. --include-error-text adds the error text, which may contain file
paths, names or keys.

Exit status: 0 when the verdict is `ready`, 1 when it names a problem or can't decide, 2 for a usage
error. Only the Python standard library is used, and Python 3.8 or later runs it.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import signal
import subprocess
import sys
import sysconfig
import tempfile
import threading
from importlib import metadata
from typing import Any, Dict, List, NoReturn, Optional, Tuple

_HOOK_DIR = "opentelemetry/instrumentation/auto_instrumentation"
_RESTARTED = "STRUCT_PYTHON_CHECK_SKIPPED_STARTUP_HOOK"


def _is_hook_dir(entry: str) -> bool:
    return entry.replace("\\", "/").rstrip("/").endswith(_HOOK_DIR)


def _skip_startup_hook() -> None:
    """Restart at once without OpenTelemetry's auto-instrumentation `sitecustomize`.

    With that hook on `PYTHONPATH` (as the OpenTelemetry Operator sets it), Python runs it before
    this file and it can start an SDK here. Replacing the process stops that SDK's threads before
    they send anything, but not what the hook already did. With `OTEL_PYTHON_DISTRO=none` and
    `OTEL_PYTHON_CONFIGURATOR=none` the hook starts nothing. The rest of `PYTHONPATH` is kept, so
    imports resolve as the application's do.
    """
    hook = getattr(sys.modules.get("sitecustomize"), "__file__", None) or ""
    if not _is_hook_dir(os.path.dirname(hook)) or os.environ.get(_RESTARTED):
        return
    environ = dict(os.environ)
    environ["PYTHONPATH"] = os.pathsep.join(
        entry or os.curdir
        for entry in (environ["PYTHONPATH"].split(os.pathsep) if environ.get("PYTHONPATH") else [])
        if not _is_hook_dir(entry))
    inert = environ.get("OTEL_PYTHON_DISTRO") == "none" and environ.get("OTEL_PYTHON_CONFIGURATOR") == "none"
    environ[_RESTARTED] = "inert" if inert else "ran"
    # A site-packages .pth can put the hook back on the path; these keep it inert after the restart.
    environ["OTEL_PYTHON_DISTRO"] = "none"
    environ["OTEL_PYTHON_CONFIGURATOR"] = "none"
    orig_argv = getattr(sys, "orig_argv", None)
    argv = orig_argv[1:] if orig_argv else _interpreter_options() + sys.argv
    os.execve(sys.executable, [sys.executable] + argv, environ)


def _interpreter_options() -> List[str]:
    """This interpreter's startup options, rebuilt from `sys.flags` where `sys.orig_argv` is missing
    (Python 3.8 and 3.9), so a restart keeps -I, -E, -s and -S."""
    flags = sys.flags
    options = ["-I"] if flags.isolated else (["-E"] if flags.ignore_environment else []) + (
        ["-s"] if flags.no_user_site else [])
    options += ["-S"] if flags.no_site else []
    options += ["-B"] if flags.dont_write_bytecode else []
    options += ["-" + "O" * flags.optimize] if flags.optimize else []
    options += ["-" + "b" * flags.bytes_warning] if flags.bytes_warning else []
    options += ["-W" + option for option in sys.warnoptions]
    options += ["-X" + (name if value is True else "%s=%s" % (name, value))
                for name, value in getattr(sys, "_xoptions", {}).items()]
    return options


if __name__ == "__main__":
    _skip_startup_hook()

CHECKER_VERSION = "3"
# The newest struct-sdk / struct-sdk-native pair this checker was verified against.
VERIFIED_SDK = "0.5.32"
VERIFIED_NATIVE = "0.2.3"
# struct-sdk releases before this one fail to import with opentelemetry-sdk 1.46.0 or later.
OTEL_IMPORT_FIX = "0.5.29"
OTEL_IMPORT_BREAK = "1.46.0"
# struct-sdk-native releases before this one refuse current Observation definitions with
# invalid_plan; struct-sdk 0.5.25 and older install them.
PLAN_NATIVE = "0.2.0"

PACKAGES = (
    "struct-sdk",
    "struct-sdk-native",
    "opentelemetry-api",
    "opentelemetry-sdk",
    "opentelemetry-exporter-otlp-proto-http",
    "opentelemetry-instrumentation-logging",
)
REPORTED = ("invalid_plan", "configuration_forbidden", "client_not_approved", "no_data_yet")
VERDICTS = (
    "ready", "sdk_missing", "import_incompatible", "native_unavailable", "plan_incompatible",
    "permission_denied", "no_matching_process", "absent_traffic", "undetermined",
)
PROBE_TIMEOUT_SECONDS = 60
_MARK = "STRUCT-PYTHON-CHECK:"

_PROBE = r'''
import json, re, sys
sys.path[:] = json.loads(sys.argv[1])
out = {}
def bounded(text):
    # At most 4,000 characters and 8,000 bytes once escaped, so two errors fit the 64 KiB tail read back.
    text = text[:4000]
    while len(json.dumps(text)) > 8000:
        text = text[:len(text) // 2]
    return text
def fits(value, pattern):
    return value if isinstance(value, str) and len(value) <= 200 and re.fullmatch(pattern, value) else None
def describe(e):
    text = str(e)
    low = text.lower()
    if isinstance(e, ModuleNotFoundError):
        category = "missing_module"
    elif any(s in low for s in ("undefined symbol", "symbol not found", "procedure could not be found")):
        category = "symbol_missing"
    elif any(s in low for s in ("wrong elf class", "invalid elf header", "incompatible architecture",
                                "not a valid win32 application", "exec format error", "glibc_", "mach-o")):
        category = "abi_mismatch"
    elif isinstance(e, ImportError) and "cannot import name" in low:
        category = "missing_name"
    elif any(s in low for s in ("shared object", "dlopen", "dll load failed", "image not found",
                                "could not find module", "error loading", "cannot load library")):
        category = "native_load_failed"
    elif isinstance(e, OSError):
        category = "os_error"
    elif isinstance(e, ImportError):
        category = "import_failed"
    else:
        category = "raised"
    found = re.search(r"cannot import name '([^']*)' from '([^']*)'", text)
    module = getattr(e, "name", None) if isinstance(e, ImportError) else None
    errno = getattr(e, "errno", None) if isinstance(e, OSError) else None
    return {"type": fits(type(e).__name__, r"[A-Za-z_][A-Za-z0-9_]*"), "category": category,
            "module": fits(found.group(2) if found else module, r"[A-Za-z_][A-Za-z0-9_.]*"),
            "name": fits(found.group(1) if found else None, r"[A-Za-z_][A-Za-z0-9_]*"),
            "errno": errno if isinstance(errno, int) else None, "text": bounded("%s: %s" % (type(e).__name__, text))}
try:
    from struct_sdk_native import capability_report
    r = capability_report()
    out["capture"] = {"available": bool(r.available), "reason": r.reason,
                      "native_version": r.native_version}
except BaseException as e:
    out["capture"] = {"error": describe(e)}
try:
    import struct_sdk
    out["sdk_import"] = {"ok": True}
except BaseException as e:
    out["sdk_import"] = {"ok": False, "error": describe(e)}
else:
    # Whether struct_sdk came from the installed distribution; only the answer is reported, no path.
    try:
        import os
        from importlib import metadata
        dist = metadata.distribution("struct-sdk")
        init = [f for f in dist.files or () if str(f).replace("\\", "/") == "struct_sdk/__init__.py"]
        loaded = getattr(struct_sdk, "__file__", None)
        if not init or not loaded:
            out["sdk_origin"] = "unknown"
        else:
            same = os.path.realpath(str(dist.locate_file(init[0]))) == os.path.realpath(loaded)
            out["sdk_origin"] = "installed" if same else "other"
    except BaseException:
        out["sdk_origin"] = "unknown"
sys.stdout.write("\nSTRUCT-PYTHON-CHECK:" + json.dumps(out) + "\n")
sys.stdout.flush()
'''
# How much of the probe's own output is read back, from the end.
PROBE_OUTPUT_TAIL_BYTES = 64 * 1024
# How much of one error's text --include-error-text keeps; the probe cuts its own the same way.
ERROR_TEXT_CHARS = 4000

_CATEGORIES = ("missing_module", "missing_name", "symbol_missing", "abi_mismatch", "native_load_failed",
               "os_error", "import_failed", "raised", "metadata_unreadable", "probe_failed")
_IDENTIFIER = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,99}")
_MODULE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*")
_TAG = re.compile(r"[A-Za-z0-9_.]+-[A-Za-z0-9_.]+-[A-Za-z0-9_.]+")


def _safe(pattern: "re.Pattern[str]", value: Any) -> Optional[str]:
    """`value` when it is a string the pattern matches whole and at most 200 characters, else None."""
    return value if isinstance(value, str) and len(value) <= 200 and pattern.fullmatch(value) else None


def _error(found: Any, raw: Dict[str, str], where: str) -> Dict[str, Any]:
    """An error reported as its type, a fixed category and fields parsed from it, never its text.

    The text goes to `raw` under `where`; only --include-error-text prints it.
    """
    found = found if isinstance(found, dict) else {}
    if isinstance(found.get("text"), str):
        raw[where] = found["text"][:ERROR_TEXT_CHARS]
    category = found.get("category") if found.get("category") in _CATEGORIES else "raised"
    errno = found.get("errno")
    error = {
        "type": _safe(_IDENTIFIER, found.get("type")) or "Exception",
        "category": category,
        "module": _safe(_MODULE, found.get("module")),
        "name": _safe(_IDENTIFIER, found.get("name")),
        "errno": errno if isinstance(errno, int) and not isinstance(errno, bool) else None,
    }
    details = [part for part in (
        error["name"] and error["module"] and "%s from %s" % (error["name"], error["module"]),
        not (error["name"] and error["module"]) and error["module"],
        error["errno"] is not None and "errno %d" % error["errno"]) if part]
    error["summary"] = "%s (%s%s)" % (error["type"], category, ": " + ", ".join(details) if details else "")
    return error


def _exception(error: BaseException, category: str, raw: Dict[str, str], where: str) -> Dict[str, Any]:
    """`_error` for an exception raised in this process."""
    errno = getattr(error, "errno", None) if isinstance(error, OSError) else None
    return _error({"type": type(error).__name__, "category": category, "errno": errno,
                   "text": "%s: %s" % (type(error).__name__, error)}, raw, where)


# --- Versions -------------------------------------------------------------------------------

_VERSION = re.compile(
    r"^v?(?:(\d+)!)?(\d+(?:\.\d+)*)(?:[-_.]?(alpha|beta|preview|pre|a|b|rc|c)[-_.]?(\d*))?"
    r"(?:[-_.]?(?:post|rev|r)[-_.]?(\d*)|-(\d+))?(?:[-_.]?dev[-_.]?(\d*))?(?:\+([a-z0-9]+(?:[-_.][a-z0-9]+)*))?$",
    re.IGNORECASE,
)
_PRE = {"a": 0, "alpha": 0, "b": 1, "beta": 1, "c": 2, "rc": 2, "pre": 2, "preview": 2}

# (release, pre-release, post-release, dev-release, local label, epoch) of one PEP 440 version.
Parsed = Tuple[Tuple[int, ...], Optional[Tuple[int, int]], Optional[int], Optional[int], Optional[str], int]


def _local(label: str) -> str:
    """A local label with PEP 440's normalization: lowercase, `.` separators, numbers without zeros."""
    return ".".join(str(int(part)) if part.isdigit() else part for part in re.split(r"[-_.]", label.lower()))


def parse_version(text: Optional[str]) -> Optional[Parsed]:
    match = _VERSION.match((text or "").strip())
    if match is None:
        return None
    epoch, release, pre, pre_n, post, implicit_post, dev, local = match.groups()
    post = implicit_post if implicit_post is not None else post
    try:
        return (
            tuple(int(part) for part in release.split(".")),
            None if pre is None else (_PRE[pre.lower()], int(pre_n or 0)),
            None if post is None else int(post or 0),
            None if dev is None else int(dev or 0),
            None if local is None else _local(local),
            int(epoch or 0),
        )
    except ValueError:  # a number past Python's integer-conversion digit limit
        return None


def _trimmed(release: Tuple[int, ...]) -> Tuple[int, ...]:
    parts = list(release)
    while len(parts) > 1 and parts[-1] == 0:
        parts.pop()
    return tuple(parts)


def _padded(release: Tuple[int, ...], length: int) -> Tuple[int, ...]:
    return (release + (0,) * length)[:length]


def _key(parsed: Parsed) -> Tuple[Any, ...]:
    release, pre, post, dev, _, epoch = parsed
    if pre is not None:
        pre_key: Tuple[int, int] = pre
    elif dev is not None and post is None:
        pre_key = (-1, 0)
    else:
        pre_key = (3, 0)
    return (epoch, _trimmed(release), pre_key, -1 if post is None else post, float("inf") if dev is None else dev)


def version_key(text: Optional[str]) -> Optional[Tuple[Any, ...]]:
    """A sortable PEP 440 key of the public version, or None for one this checker can't read."""
    parsed = parse_version(text)
    return None if parsed is None else _key(parsed)


def older(version: Optional[str], than: str) -> Optional[bool]:
    mine, theirs = version_key(version), version_key(than)
    return None if mine is None or theirs is None else mine < theirs


def _clause(version: str, mine: Parsed, op: str, bound: str) -> Optional[bool]:
    if op == "===":
        return version.strip().lower() == bound.lower()
    if bound.endswith(".*"):
        wildcard = re.match(r"^(?:(\d+)!)?(\d+(?:\.\d+)*)$", bound[:-2])
        if op not in ("==", "!=") or wildcard is None:
            return None
        try:
            prefix = tuple(int(part) for part in wildcard.group(2).split("."))
            epoch = int(wildcard.group(1) or 0)
        except ValueError:
            return None
        return (mine[5] == epoch and _padded(mine[0], len(prefix)) == prefix) == (op == "==")
    theirs = parse_version(bound)
    if theirs is None or (theirs[4] is not None and op not in ("==", "!=")):
        return None
    if op in ("==", "!="):
        equal = _key(mine) == _key(theirs) and (theirs[4] is None or mine[4] == theirs[4])
        return equal == (op == "==")
    a, b = _key(mine), _key(theirs)
    same_release = (mine[5], _trimmed(mine[0])) == (theirs[5], _trimmed(theirs[0]))
    if op == "~=":
        if len(theirs[0]) < 2:
            return None
        prefix = theirs[0][:-1]
        return a >= b and mine[5] == theirs[5] and _padded(mine[0], len(prefix)) == prefix
    if op == "<":
        # As current pip and uv read it: below a final bound means below its first development build.
        if same_release and theirs[1] is None and theirs[3] is None:
            return a < b[:4] + (0,) if theirs[2] is not None else False
        return a < b
    if op == ">":
        # Above a final or pre-release bound excludes its own post-releases, which share its pre-release segment.
        excluded = same_release and theirs[2] is None and theirs[3] is None and mine[1] == theirs[1]
        return a > b and not excluded
    return {"<=": a <= b, ">=": a >= b}[op]


def satisfies(version: str, specifier: str) -> Optional[bool]:
    """Whether a version meets a comma-separated specifier, or None when either can't be read."""
    mine = parse_version(version)
    if mine is None:
        return None
    unknown = False
    for clause in filter(None, (part.strip() for part in specifier.split(","))):
        match = re.match(r"^(===|~=|==|!=|<=|>=|<|>)\s*(\S+)$", clause)
        if match is None:
            return None
        ok = _clause(version, mine, *match.groups())
        if ok is False:
            return False
        unknown = unknown or ok is None
    return None if unknown else True


def parse_requirement(text: str, environment: Optional[Dict[str, str]] = None) -> Optional[Tuple[str, str]]:
    """(name, specifier) for a requirement that applies to this interpreter, with no extra requested.

    None when its environment marker is false (an extra's requirement, say). A specifier with a clause
    that isn't an operator and one PEP 440 version (or `==`/`!=` wildcard), with whitespace inside a
    version or unbalanced parentheses, a direct reference (`name @ url`, whose URL is never kept) and a
    marker that can't be evaluated give "unreadable", which no version satisfies or fails. Text with no package name gives ("", "unreadable"), never its text.
    """
    requirement, has_marker, marker = text.partition(";")
    active = marker_applies(marker, _marker_environment() if environment is None else environment) if has_marker else True
    if active is False:
        return None
    name = re.match(r"^[ \t]*(%s)" % _NAME, requirement)
    if name is None:
        return "", UNREADABLE
    if "@" in requirement or active is None:
        return normalize(name.group(1)), UNREADABLE
    match = re.match(r"^[ \t]*(%s)[ \t]*(?:\[[ \t]*(?:%s[ \t]*(?:,[ \t]*%s[ \t]*)*)?\])?(.*)$" % (_NAME, _NAME, _NAME), requirement)
    if match is None:
        return normalize(name.group(1)), UNREADABLE
    rest = match.group(2).strip(" \t")
    if rest.startswith("(") != rest.endswith(")"):
        return normalize(match.group(1)), UNREADABLE
    rest = rest[1:-1].strip(" \t") if rest.startswith("(") else rest
    clauses = [re.fullmatch(r"[ \t]*(===|~=|==|!=|<=|>=|<|>)[ \t]*([^ \t]+)[ \t]*", clause) for clause in rest.split(",")] if rest else []
    specifier = ",".join(clause.group(1) + clause.group(2) for clause in clauses if clause)
    readable = all(clauses) and all(map(_readable_clause, specifier.split(",") if specifier else []))
    return normalize(match.group(1)), specifier if readable else UNREADABLE


def _marker_holds(text: str) -> bool:
    """Whether a requirement's environment marker certainly holds here (no marker holds)."""
    _, has_marker, marker = text.partition(";")
    return not has_marker or marker_applies(marker, _marker_environment()) is True


def _marker_environment() -> Dict[str, str]:
    """PEP 508 marker variables for this interpreter, with no extra requested."""
    implementation = sys.implementation
    version = implementation.version
    return {
        "python_version": "%d.%d" % sys.version_info[:2],
        "python_full_version": platform.python_version(),
        "os_name": os.name,
        "sys_platform": sys.platform,
        "platform_system": platform.system(),
        "platform_machine": platform.machine(),
        "platform_release": platform.release(),
        "platform_version": platform.version(),
        "platform_python_implementation": platform.python_implementation(),
        "implementation_name": implementation.name,
        "implementation_version": "%d.%d.%d" % version[:3] + (
            "" if version.releaselevel == "final" else version.releaselevel[0] + str(version.serial)),
        "extra": "",
    }


_NAME = r"[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?"
_MARKER_TOKEN = re.compile(r"[ \t]*(?:('[^']*'|\"[^\"]*\")|(===|==|!=|<=|>=|~=|<|>|not[ \t]+in\b|in\b)|([()])|([A-Za-z_][A-Za-z0-9_.]*))")


def marker_applies(marker: str, environment: Dict[str, str]) -> Optional[bool]:
    """Whether a PEP 508 environment marker holds: True, False, or None when it can't be evaluated."""
    tokens: List[Tuple[str, str]] = []
    position, marker = 0, marker.strip(" \t")
    while position < len(marker) and len(marker) <= 1000:
        found = _MARKER_TOKEN.match(marker, position)
        if found is None or found.end() == position:
            return None
        kind = ("string", "op", "paren", "word")[next(i for i, part in enumerate(found.groups()) if part is not None)]
        value = found.group(found.lastindex or 0)
        tokens.append((kind, re.sub(r"[ \t]+", " ", value) if kind == "op" else value))
        position = found.end()
    if not tokens or len(marker) > 1000:
        return None
    try:
        result, rest = _marker_or(tokens, environment)
    except (IndexError, KeyError, ValueError, RecursionError):
        return None
    return result if not rest else None


def _marker_or(tokens: List[Tuple[str, str]], environment: Dict[str, str]) -> Tuple[Optional[bool], List[Tuple[str, str]]]:
    values = []
    value, tokens = _marker_and(tokens, environment)
    values.append(value)
    while tokens and tokens[0] == ("word", "or"):
        value, tokens = _marker_and(tokens[1:], environment)
        values.append(value)
    return (True if True in values else None if None in values else False), tokens


def _marker_and(tokens: List[Tuple[str, str]], environment: Dict[str, str]) -> Tuple[Optional[bool], List[Tuple[str, str]]]:
    values = []
    value, tokens = _marker_atom(tokens, environment)
    values.append(value)
    while tokens and tokens[0] == ("word", "and"):
        value, tokens = _marker_atom(tokens[1:], environment)
        values.append(value)
    return (False if False in values else None if None in values else True), tokens


def _marker_atom(tokens: List[Tuple[str, str]], environment: Dict[str, str]) -> Tuple[Optional[bool], List[Tuple[str, str]]]:
    if tokens[0] == ("paren", "("):
        value, tokens = _marker_or(tokens[1:], environment)
        if tokens[0] != ("paren", ")"):
            raise ValueError("unbalanced")
        return value, tokens[1:]
    (left_kind, left), (op_kind, op), (right_kind, right) = tokens[:3]
    if op_kind != "op" or left_kind not in ("string", "word") or right_kind not in ("string", "word"):
        raise ValueError("not a comparison")
    left = left[1:-1] if left_kind == "string" else environment[left]
    right = right[1:-1] if right_kind == "string" else environment[right]
    return _marker_compare(left, op, right), tokens[3:]


def _marker_compare(left: str, op: str, right: str) -> Optional[bool]:
    if op in ("in", "not in"):
        return (left in right) == (op == "in")
    if op != "===" and parse_version(left) is not None and _readable_clause(op + right):
        return satisfies(left, op + right)
    if op in ("==", "!=", "==="):
        return (left == right) == (op != "!=")
    return None


def _readable_clause(clause: str) -> bool:
    match = re.fullmatch(r"(===|~=|==|!=|<=|>=|<|>)(.+)", clause)
    if match is None:
        return False
    op, bound = match.groups()
    if (op == "===" or not bound.endswith(".*")) and not _command_safe(bound):
        return False
    # Readable only when the comparison is defined for this operator and bound: not ~= with a
    # one-part version, nor a local version with anything but == or !=.
    return satisfies("0", clause) is not None


def requirement_text(parsed: Tuple[str, str]) -> str:
    """A parsed requirement written back so `parse_requirement` reads the same pair, unreadable included."""
    name, specifier = parsed
    if not name:
        return UNREADABLE_REQUIREMENT
    return "%s (%s)" % (name, specifier) if specifier == UNREADABLE else name + specifier


def normalize(name: str) -> str:
    return re.sub(r"[-_.]+", "-", name).lower()


# --- Facts ----------------------------------------------------------------------------------


UNREADABLE = "unreadable"
# How a Requires-Dist entry with no package name is reported, in place of its text.
UNREADABLE_REQUIREMENT = "(unreadable requirement)"


def shown_version(version: Any) -> Optional[str]:
    """A version as the checker reports it: a PEP 440 version made of version characters only, else
    "unreadable"; None stays None."""
    if version is None:
        return None
    text = str(version).strip()
    return text if _command_safe(text) else UNREADABLE


def _installed(name: str, errors: List[str], raw: Dict[str, str]) -> Optional[str]:
    """The installed version (see `shown_version`); None when absent. A distribution that can't be
    read is an error."""
    try:
        version = (metadata.distribution(name).metadata.get_all("Version") or [""])[0]
        if not str(version).strip():
            raise ValueError("installed distribution has no Version metadata")
        return shown_version(version)
    except metadata.PackageNotFoundError:
        return None
    except Exception as error:
        errors.append("%s: %s" % (name, _exception(error, "metadata_unreadable", raw, name)["summary"]))
        return None


def _wheel_tags(name: str) -> List[str]:
    try:
        text = metadata.distribution(name).read_text("WHEEL") or ""
    except Exception:
        return []
    return [_safe(_TAG, line.split(":", 1)[1].strip()) or UNREADABLE for line in text.splitlines() if line.startswith("Tag:")]


def _requires(name: str, errors: List[str], raw: Dict[str, str]) -> Optional[List[str]]:
    """The distribution's Requires-Dist; None when it can't be read, which is recorded as an error."""
    try:
        return list(metadata.requires(name) or [])
    except metadata.PackageNotFoundError:
        return []
    except Exception as error:
        where = "%s requirements" % name
        errors.append("%s: %s" % (where, _exception(error, "metadata_unreadable", raw, where)["summary"]))
        return None


def _libc() -> Optional[str]:
    try:
        lib, ver = platform.libc_ver()
    except Exception:
        return None
    return "%s %s" % (lib, ver) if lib else None


def _key_kind(environ: Dict[str, str]) -> str:
    key = environ.get("STRUCT_INGEST_KEY", "").strip()
    if not key:
        return "not_set"
    if key.startswith("pk-v2."):
        return "signed_ingest"
    if key.startswith("pk-"):
        return "telemetry_only_ingest"
    if key.startswith("sk-"):
        return "api_key"
    if key.startswith("ak-"):
        return "administrator_key"
    return "unrecognized"


def _service(environ: Dict[str, str]) -> Dict[str, Optional[str]]:
    attributes: Dict[str, str] = {}
    for item in environ.get("OTEL_RESOURCE_ATTRIBUTES", "").split(","):
        name, sep, value = item.partition("=")
        if sep:
            attributes[name.strip()] = value.strip()
    name = environ.get("OTEL_SERVICE_NAME") or attributes.get("service.name")
    environment = attributes.get("deployment.environment.name") or attributes.get("deployment.environment")
    return {
        "name": _identity(name),
        "environment": _identity(environment),
    }


def _identity(value: Optional[str]) -> Optional[str]:
    """A service name or environment as reported: one plain token, never key-shaped, else "unreadable"."""
    if not value:
        return None
    if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:@+-]{0,99}", value) and not re.match(r"(?:pk|sk|ak)-", value):
        return value
    return UNREADABLE


def _observations_switch(environ: Dict[str, str]) -> Optional[str]:
    """STRUCT_OBSERVATIONS as the SDK reads it: "off" for off, false or 0, "on" for any other value."""
    value = environ.get("STRUCT_OBSERVATIONS")
    if value is None:
        return None
    return "off" if value.strip().lower() in ("off", "false", "0") else "on"


def _manager(directory: str) -> str:
    for marker, name in (
        ("uv.lock", "uv"), ("poetry.lock", "poetry"), ("Pipfile.lock", "pipenv"),
        ("Pipfile", "pipenv"), ("pdm.lock", "pdm"),
    ):
        if os.path.exists(os.path.join(directory, marker)):
            return name
    return "pip"


def _import_finders() -> List[str]:
    """Import finders that startup code added to this interpreter, such as editable installs'.

    The probe runs without startup code, so it can't use them.
    """
    found = []
    for finder in sys.meta_path:
        kind = finder if isinstance(finder, type) else type(finder)
        module = getattr(kind, "__module__", "") or ""
        if module in ("builtins", "_frozen_importlib", "_frozen_importlib_external", "importlib.machinery",
                      "_distutils_hack", "_virtualenv", "zipimport", "six"):
            continue
        name = _safe(_MODULE, "%s.%s" % (module, getattr(kind, "__qualname__", kind.__name__))) or UNREADABLE
        if name not in found:
            found.append(name)
    return found


def search_path() -> List[str]:
    """This interpreter's import path, absolute, without OpenTelemetry's auto-instrumentation hook.

    The probe imports with exactly this path, so it sees what the application sees, relative
    `PYTHONPATH` entries included, but no `sitecustomize` that would start instrumentation.
    """
    paths = []
    for entry in sys.path:
        entry = os.path.abspath(entry or os.curdir)
        if _is_hook_dir(entry):
            continue
        if entry not in paths:
            paths.append(entry)
    return paths


class _Tail(threading.Thread):
    """Reads a stream to its end, keeping only its last PROBE_OUTPUT_TAIL_BYTES in memory."""

    def __init__(self, stream: Any) -> None:
        super().__init__(daemon=True)
        self.stream, self.kept = stream, b""
        if stream is None:
            raise ValueError("the import check has no output stream")

    def run(self) -> None:
        for chunk in iter(lambda: self.stream.read1(65536), b""):
            self.kept = (self.kept + chunk)[-PROBE_OUTPUT_TAIL_BYTES:]

    def text(self) -> str:
        self.join(5)
        return self.kept.decode("utf-8", "replace")


def _end(child: "subprocess.Popen[bytes]") -> None:
    """Stop the probe and its POSIX process group (it leads its own session, so never the checker's).

    A descendant that moves to another process group or session isn't covered.
    """
    if os.name == "posix":
        try:
            os.killpg(child.pid, 9)
        except OSError:
            pass
    if child.poll() is None:
        child.kill()
    child.wait()


class _Cancelled(BaseException):
    """SIGTERM or SIGINT arrived while the probe ran."""


_CANCEL: Dict[str, Any] = {"armed": False, "pending": None}


def _on_cancel(signum: int, frame: Any) -> None:
    """Record SIGTERM or SIGINT; raise only where cleanup of the started probe is guaranteed to run."""
    if _CANCEL["pending"] is None:
        _CANCEL["pending"] = signum
    if _CANCEL["armed"]:
        _CANCEL["armed"] = False
        raise _Cancelled()


def _arm() -> None:
    """From here on a cancelling signal raises at once; one recorded before now raises immediately."""
    _CANCEL["armed"] = True
    if _CANCEL["pending"] is not None:
        _CANCEL["armed"] = False
        raise _Cancelled()


def probe(paths: Optional[List[str]] = None, raw: Optional[Dict[str, str]] = None) -> Dict[str, Any]:
    """The import check; a SIGTERM or SIGINT while it runs stops the probe's process group and removes its
    directory first, then is handled as the handler the checker had before would handle it."""
    _CANCEL.update(armed=False, pending=None)
    previous: Dict[int, Any] = {}
    try:
        for signum in (signal.SIGTERM, signal.SIGINT):
            if signal.getsignal(signum) is not signal.SIG_IGN:
                previous[signum] = signal.signal(signum, _on_cancel)
    except (ValueError, OSError, AttributeError):
        pass
    found: Dict[str, Any] = {}
    try:
        found = _probe(paths, {} if raw is None else raw)
    except _Cancelled:
        pass
    finally:
        _CANCEL["armed"] = False
        for signum, handler in previous.items():
            signal.signal(signum, signal.SIG_DFL if handler is None else handler)
    signum = _CANCEL["pending"]
    if signum is not None:
        handler = previous.get(signum)
        if callable(handler):
            handler(signum, None)
        else:
            os.kill(os.getpid(), signum)
        raise SystemExit(128 + signum)
    return found


def _probe(paths: Optional[List[str]], raw: Dict[str, str]) -> Dict[str, Any]:
    """Import the SDK and read the native capability report in an isolated child process.

    `-I -S` keeps the child's startup from reading `PYTHONPATH`, the user's site or any site
    directory's `.pth` files and `sitecustomize`, so no startup hook runs; the child then imports
    with `paths`. Only the last part of its output is kept, in memory; captured output isn't written to
    disk (the imports themselves may write `__pycache__` files, as any import does).
    """
    try:
        with tempfile.TemporaryDirectory() as cwd:
            child = subprocess.Popen(
                [sys.executable, "-I", "-S", "-c", _PROBE, json.dumps(search_path() if paths is None else paths)],
                cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL,
                start_new_session=os.name == "posix",
            )
            readers: List[_Tail] = []
            code: Optional[int] = None
            try:
                _arm()
                for stream in (child.stdout, child.stderr):
                    reader = _Tail(stream)
                    reader.start()
                    readers.append(reader)
                try:
                    code = child.wait(timeout=PROBE_TIMEOUT_SECONDS)
                except subprocess.TimeoutExpired:
                    pass
            finally:
                _CANCEL["armed"] = False
                _end(child)
                stdout, stderr = (reader.text() for reader in readers) if len(readers) == 2 else ("", "")
                for reader in readers:
                    if not reader.is_alive():
                        reader.stream.close()
            if code is None:
                return {"ran": False, "category": "timeout",
                        "error": "the import check timed out after %d s" % PROBE_TIMEOUT_SECONDS}
    except Exception as error:
        return {"ran": False, "category": "probe_failed",
                "error": _exception(error, "probe_failed", raw, "probe")["summary"]}
    last = (stderr.strip().splitlines() or ["no output"])[-1]
    for line in reversed(stdout.splitlines()):
        if line.startswith(_MARK):
            try:
                found = json.loads(line[len(_MARK):])
            except ValueError:
                break
            if not isinstance(found, dict):
                break
            if code != 0 and (found.get("sdk_import") or {}).get("ok") is not False:
                raw["probe"] = last[:ERROR_TEXT_CHARS]
                return {"ran": False, "category": "crashed",
                        "error": "the import check reported its result, then exited with status %d" % code}
            return {"ran": True, **_probe_result(found, raw)}
    raw["probe"] = last[:ERROR_TEXT_CHARS]
    return {"ran": False, "category": "crashed", "error": "the import check exited with status %d" % code}


def _probe_result(found: Dict[str, Any], raw: Dict[str, str]) -> Dict[str, Any]:
    """The probe's report with only fields the checker parsed and checked; error text goes to `raw`."""
    result: Dict[str, Any] = {}
    capture: Dict[str, Any] = found["capture"] if isinstance(found.get("capture"), dict) else {}
    if "error" in capture:
        error = _error(capture["error"], raw, "capture")
        result["capture"] = {"error": error.pop("summary"), "detail": error}
    elif capture:
        result["capture"] = {
            "available": capture.get("available") is True,
            "reason": _safe(_IDENTIFIER, capture.get("reason")) or (None if capture.get("reason") is None else UNREADABLE),
            "native_version": shown_version(capture.get("native_version")),
        }
    sdk_import: Dict[str, Any] = found["sdk_import"] if isinstance(found.get("sdk_import"), dict) else {}
    if sdk_import.get("ok") is True:
        result["sdk_import"] = {"ok": True}
    elif sdk_import:
        error = _error(sdk_import.get("error"), raw, "sdk_import")
        result["sdk_import"] = {"ok": False, "error": error.pop("summary"), "detail": error}
    if "sdk_origin" in found:
        result["sdk_origin"] = found["sdk_origin"] if found["sdk_origin"] in ("installed", "other") else "unknown"
    return result


def collect(run_probe: bool = True, environ: Optional[Dict[str, str]] = None,
            directory: Optional[str] = None) -> Dict[str, Any]:
    environ = dict(os.environ if environ is None else environ)
    free_threaded = bool(sysconfig.get_config_var("Py_GIL_DISABLED"))
    errors: List[str] = []
    texts: Dict[str, str] = {}
    packages = {name: _installed(name, errors, texts) for name in PACKAGES}
    raw = _requires("struct-sdk", errors, texts)
    requires = None if raw is None else [parse_requirement(r) for r in raw]
    dependencies = {
        parsed[0]: _installed(parsed[0], errors, texts)
        for parsed in requires or [] if parsed and parsed[0] and parsed[0] not in packages
    }
    # OpenTelemetry's own packages pin each other exactly; their requirements are checked too.
    otel_requires: Dict[str, Optional[List[str]]] = {}
    # Which OpenTelemetry packages each one reaches, and whether that requirement's marker holds.
    edges: Dict[str, List[Tuple[str, bool]]] = {"struct-sdk": [
        (parsed[0], _marker_holds(text)) for text, parsed in zip(raw or [], requires or [])
        if parsed and parsed[0].startswith("opentelemetry-")]}
    pending = [name for name, _ in edges["struct-sdk"]]
    while pending:
        name = pending.pop()
        if name in otel_requires:
            continue
        if name not in packages and name not in dependencies:
            dependencies[name] = _installed(name, errors, texts)
        if (packages.get(name) if name in packages else dependencies.get(name)) is None:
            continue
        raw_otel = _requires(name, errors, texts)
        pairs = [] if raw_otel is None else [(text, parse_requirement(text)) for text in raw_otel]
        otel_requires[name] = None if raw_otel is None else [requirement_text(p) for _, p in pairs if p]
        edges[name] = []
        for text, parsed in pairs:
            if not parsed or not parsed[0]:
                continue
            required = parsed[0]
            if required not in packages and required not in dependencies:
                dependencies[required] = _installed(required, errors, texts)
            if required.startswith("opentelemetry-"):
                edges[name].append((required, _marker_holds(text)))
                pending.append(required)
    # A package counts as used only along requirements whose markers hold. One reached only through
    # a marker that can't be evaluated may not be used at all, so what it requires proves nothing.
    applies, frontier = set(), ["struct-sdk"]
    while frontier:
        for required, holds in edges.get(frontier.pop(), []):
            if holds and required not in applies:
                applies.add(required)
                frontier.append(required)
    return {
        "python": {
            "implementation": sys.implementation.name,
            "version": platform.python_version(),
            "cache_tag": sys.implementation.cache_tag,
            "soabi": sysconfig.get_config_var("SOABI"),
            "free_threaded": free_threaded,
            "platform": sys.platform,
            "machine": platform.machine(),
            "libc": _libc(),
            "macos": _safe(re.compile(r"\d+(?:\.\d+)*"), platform.mac_ver()[0]) if sys.platform == "darwin" else None,
        },
        "packages": packages,
        "metadata_errors": errors,
        "sdk_requires": None if requires is None else [requirement_text(parsed) for parsed in requires if parsed],
        "dependencies": dependencies,
        "otel_requires": otel_requires,
        "otel_uncertain": sorted(set(otel_requires) - applies),
        "import_finders": _import_finders(),
        "native_wheel_tags": _wheel_tags("struct-sdk-native"),
        "probe": {"ran": False, "category": "skipped", "error": "skipped (--metadata-only)"} if not run_probe else (
            {"ran": False, "category": "skipped", "error": "skipped on Windows, where Observations aren't supported"}
            if sys.platform == "win32" else probe(raw=texts)),
        "key": _key_kind(environ),
        "service": _service(environ),
        "observations_env": _observations_switch(environ),
        "startup_hook": environ.get(_RESTARTED) or None,
        "manager": _manager(directory or os.getcwd()),
        # Error messages as raised; they may contain file paths. Printed only with --include-error-text.
        "error_text": texts,
    }


# --- Diagnosis ------------------------------------------------------------------------------


def capture_supported(python: Dict[str, Any]) -> Tuple[bool, str]:
    """Whether current native builds can capture here, and why not; mirrors capability_report()."""
    version = tuple(int(part) for part in re.findall(r"\d+", python.get("version") or "")[:3])
    if python.get("implementation") != "cpython":
        return False, "Observations need CPython; this is %s" % python.get("implementation")
    if version[:2] not in ((3, 12), (3, 13), (3, 14)):
        return False, "Observations need CPython 3.12, 3.13 or 3.14.5+; this is %s" % python.get("version")
    if version[:2] == (3, 14) and version < (3, 14, 5):
        return False, "Observations need CPython 3.14.5 or later on 3.14; this is %s" % python.get("version")
    if python.get("free_threaded"):
        return False, "Observations need a CPython build with the interpreter lock; this one is free-threaded"
    pair = (python.get("platform"), python.get("machine"))
    if pair not in {("darwin", "arm64"), ("darwin", "x86_64"), ("linux", "x86_64"), ("linux", "aarch64")}:
        return False, "Observations need Linux or macOS on x86_64 or arm64; this is %s %s" % pair
    return True, ""


def _wheel_runtime(python: Dict[str, Any]) -> Tuple[Optional[Tuple[str, str]], Optional[Tuple[str, str]]]:
    """(too old, can't tell): why no compiled native wheel fits this system, and where one does.

    Compiled wheels need glibc 2.28+ or musl 1.2+ on Linux and macOS 11+.
    """
    if python.get("platform") == "darwin":
        found = re.match(r"^(\d+)", python.get("macos") or "")
        if found and int(found.group(1)) < 11:
            return ("This is macOS %s, older than 11" % python["macos"], "macOS 11 or later"), None
        return None, None
    if python.get("platform") != "linux":
        return None, None
    glibc = re.match(r"^glibc (\d+)\.(\d+)", python.get("libc") or "")
    if glibc:
        if (int(glibc.group(1)), int(glibc.group(2))) < (2, 28):
            return ("This system's glibc %s.%s is older than 2.28" % glibc.groups(),
                    "a base image with glibc 2.28 or later (for example Debian 11, Ubuntu 20.04 or RHEL 8)"), None
        return None, None
    return None, ("this system uses musl older than 1.2 (Alpine before 3.13) or glibc older than 2.28",
                  "a base image with musl 1.2+ or glibc 2.28+")


def upgrade_command(manager: str) -> str:
    spec = '"struct-sdk>=%s"' % VERIFIED_SDK
    return {
        "uv": "uv add %s" % spec,
        "poetry": "poetry add %s" % spec,
        "pipenv": "pipenv install %s" % spec,
        "pdm": "pdm add %s" % spec,
    }.get(manager, "python -m pip install --upgrade %s (and update your requirements file)" % spec)


def _upgrade(facts: Dict[str, Any]) -> str:
    return (
        "Upgrade with your dependency manager: %s, keeping struct-sdk-native unpinned so struct-sdk "
        "installs its own exact native version. Then restart every process of the service. %s"
        % (upgrade_command(facts.get("manager") or "pip"), CONFIRM)
    )


# Creates a key that sends telemetry and reads only the named pair, on Struct Cloud and on self-hosted
# Struct in either key issuance mode (an API key from the default legacy mode can't send telemetry).
SDK_KEY_COMMAND = (
    'struct keys ingest create --name "<service>-<environment>-sdk" --grant <service>:<environment>'
)

# A process restates an unresolved condition every four minutes, so a five-minute window that starts
# after a restart holds the running processes' conditions and none from the processes it stopped.
PATH_NOTE = (
    " The import check used this checker's import path, which starts with the checker's own folder "
    "unless Python runs with -I or -P. So it finds a local struct_sdk only when the checker is saved in "
    "the application's first import folder: its entry script's folder, or the folder it runs from with "
    "-m or a server command such as uvicorn or gunicorn."
)
CONFIRM = (
    "Once the restarted service has run for five minutes, send one new request through the observed "
    "code and run 'struct observations verify <scope-id> --since 5m': a configuration_* condition it "
    "still reports comes from a running process, and conditions from processes that stopped are left out."
)


def _command_safe(version: Optional[str]) -> bool:
    """Whether a metadata version may appear in a command: a PEP 440 version and nothing else."""
    return version_key(version) is not None and re.fullmatch(r"[A-Za-z0-9.!+_-]+", version or "") is not None


def _native_reinstall(native: str) -> str:
    """The reinstall commands for one native version. Only a version that parses reaches a command,
    and the whole argument is single-quoted, so metadata never runs as shell."""
    assert _command_safe(native)
    return ("for uv: uv sync --reinstall-package struct-sdk-native; for pip: python -m pip install "
            "--force-reinstall --no-deps 'struct-sdk-native==%s'" % native)


def _result(verdict: str, certainty: str, reason: Optional[str], why: str, recovery: str) -> Dict[str, Any]:
    assert verdict in VERDICTS and certainty in ("confirmed", "likely", "possible")
    return {"verdict": verdict, "certainty": certainty, "reason": reason, "why": why, "recovery": recovery}


def diagnose(facts: Dict[str, Any], reported: Optional[str] = None,
             service_telemetry: Optional[str] = None) -> Dict[str, Any]:
    packages = facts.get("packages") or {}
    sdk, native = packages.get("struct-sdk"), packages.get("struct-sdk-native")
    otel_sdk = packages.get("opentelemetry-sdk")
    probe_facts = facts.get("probe") or {}
    sdk_import = probe_facts.get("sdk_import") or {}
    import_error = sdk_import.get("error") if sdk_import.get("ok") is False else None
    behind = sdk is not None and older(sdk, VERIFIED_SDK) is True
    unreadable = [e for e in facts.get("metadata_errors") or [] if e.startswith(("struct-sdk:", "struct-sdk-native:"))]

    if unreadable:
        return _result(
            "undetermined", "possible", unreadable[0],
            "The installed package metadata could not be read, so the checker can't tell what is installed.",
            "Reinstall struct-sdk with your dependency manager (%s), then run this checker again."
            % upgrade_command(facts.get("manager") or "pip"),
        )
    if sdk is None:
        return _result(
            "sdk_missing", "confirmed", None,
            "struct-sdk is not installed for this interpreter. Run the checker with the same Python the service uses.",
            _upgrade(facts),
        )

    # 1. Import incompatibility: a known-broken OpenTelemetry pairing, or an unmet requirement.
    if otel_sdk and older(sdk, OTEL_IMPORT_FIX) is True and older(otel_sdk, OTEL_IMPORT_BREAK) is False:
        return _result(
            "import_incompatible", "confirmed" if import_error else "likely", import_error,
            "struct-sdk %s can't import with opentelemetry-sdk %s: releases before %s fail with "
            "OpenTelemetry %s or later, which %s fixed." % (sdk, otel_sdk, OTEL_IMPORT_FIX, OTEL_IMPORT_BREAK, OTEL_IMPORT_FIX),
            _upgrade(facts),
        )
    unmet, unchecked = [], []
    if version_key(sdk) is None:
        unchecked.append("struct-sdk version %s" % sdk)
    if facts.get("sdk_requires") is None:
        unchecked.append("struct-sdk's requirements (its metadata could not be read)")
    dependencies = facts.get("dependencies") or {}
    owners: List[Tuple[str, Optional[List[str]]]] = [("struct-sdk", facts.get("sdk_requires"))]
    for owner, owned in sorted((facts.get("otel_requires") or {}).items()):
        if owned is None:
            unchecked.append("%s's requirements (its metadata could not be read)" % owner)
        owners.append((owner, owned))
    uncertain = set(facts.get("otel_uncertain") or [])
    for owner, owned in owners:
        owner_version = packages.get(owner) if owner in packages else dependencies.get(owner)
        by = "" if owner == "struct-sdk" else ", required by %s %s" % (owner, owner_version)
        if owner in uncertain:
            by += ", which may not apply"
        for requirement in owned or []:
            parsed = parse_requirement(requirement)
            if parsed is None:
                continue
            name, specifier = parsed
            if not name:
                unchecked.append("an unreadable requirement" + by)
                continue
            if name not in packages and name not in dependencies:
                continue
            installed = packages.get(name) if name in packages else dependencies.get(name)
            if installed is None and any(e.startswith(name + ":") for e in facts.get("metadata_errors") or []):
                unchecked.append("%s %s%s (its metadata could not be read)" % (name, specifier or "(any version)", by))
                continue
            if installed is None and specifier == UNREADABLE:
                # Its marker or constraint can't be read, so it may not apply: absence proves nothing.
                unchecked.append("%s %s%s (not installed)" % (name, specifier, by))
                continue
            met = None if installed is None else satisfies(installed, specifier)
            if owner in uncertain and (installed is None or met is False):
                unchecked.append("%s %s%s (installed: %s)" % (name, specifier or "(any version)", by, installed or "missing"))
            elif installed is None or met is False:
                unmet.append("%s %s%s (installed: %s)" % (name, specifier or "(any version)", by, installed or "missing"))
            elif met is None:
                unchecked.append("%s %s%s" % (name, specifier or "(any version)", by))
    if unmet:
        return _result(
            "import_incompatible", "confirmed" if import_error else "likely", import_error,
            "struct-sdk %s and the OpenTelemetry packages it uses require %s. The packages were installed "
            "out of step, for example with --no-deps or a separate pin." % (sdk, "; ".join(unmet)),
            _upgrade(facts) if behind else
            "Reinstall with your dependency manager so it resolves struct-sdk's own requirements: %s, "
            "removing any separate struct-sdk-native or OpenTelemetry pin that conflicts. Then restart the service."
            % upgrade_command(facts.get("manager") or "pip"),
        )
    finders = facts.get("import_finders") or []
    if finders and probe_facts.get("ran"):
        return _result(
            "undetermined", "possible", "import finders the check can't use: %s" % ", ".join(finders),
            "This interpreter resolves some imports through finders that startup code installed (for example "
            "an editable install). The checker's import check runs without startup code, so its result "
            "(%s) may not match the application's." % ("import ok" if sdk_import.get("ok") else import_error or "no result"),
            "Run 'python -c \"import struct_sdk, struct_sdk_native; print(struct_sdk_native.capability_report())\"' "
            "with the service's interpreter and report its output with this checker's --json output to Struct.",
        )
    origin = probe_facts.get("sdk_origin")
    if sdk_import.get("ok") is True and origin == "other":
        return _result(
            "import_incompatible", "likely", "struct_sdk is not the installed struct-sdk %s" % sdk,
            "import struct_sdk loads a copy other than the installed struct-sdk distribution: a local "
            "struct_sdk module or another checkout earlier on the import path shadows it.",
            "Find the copy with 'python -c \"import struct_sdk; print(struct_sdk.__file__)\"' using the "
            "service's interpreter, remove or rename it (or drop its directory from PYTHONPATH), then run "
            "this checker again.",
        )
    if sdk_import.get("ok") is True and origin != "installed":
        unchecked.append("where struct_sdk was imported from")
    if import_error:
        return _result(
            "import_incompatible", "confirmed", import_error,
            "import struct_sdk fails with this error. The checker can't name the cause from the "
            "installed package metadata.",
            _upgrade(facts) if behind else
            "Reinstall struct-sdk in a clean environment with your dependency manager. If the same "
            "error remains, report it to Struct with this checker's --json output.",
        )

    capture = probe_facts.get("capture") or {}
    loaded = capture.get("native_version")
    loaded_key, native_key = version_key(loaded), version_key(native)
    if native and loaded and (loaded_key is None or not _command_safe(native)) and loaded != native:
        unchecked.append("native module version %s against distribution %s" % (loaded, native))
    elif native and loaded and loaded_key != native_key:
        return _result(
            "import_incompatible", "likely", "native module %s, distribution %s" % (loaded, native),
            "The struct-sdk-native module that loads (%s) is not the installed distribution (%s): a stale "
            "copy or another path shadows it." % (loaded, native),
            "Remove other struct-sdk-native copies from the import path, then reinstall struct-sdk-native %s "
            "with your dependency manager (%s) and run this checker again." % (native, _native_reinstall(native)),
        )

    # 2. Native capture runtime unavailable.
    supported, unsupported_why = capture_supported(facts.get("python") or {})
    tags = facts.get("native_wheel_tags") or []
    fallback = bool(tags) and all(tag.endswith("-none-any") for tag in tags)
    if not supported:
        return _result(
            "native_unavailable", "confirmed", capture.get("reason") or "unsupported_platform",
            unsupported_why + ". Telemetry still works on this interpreter; only Observations are unavailable.",
            "To capture Observations, run the service on CPython 3.12, 3.13 or 3.14.5+ (with the "
            "interpreter lock) on Linux or macOS, x86_64 or arm64, then reinstall its dependencies there.",
        )
    if native is None or capture.get("available") is False or (fallback and not capture):
        reason = capture.get("reason") or ("native_module_missing" if native and fallback else None)
        if native is None:
            why = "struct-sdk-native is not installed."
        elif fallback or reason == "native_module_missing":
            why = ("struct-sdk-native %s is the fallback wheel (py3-none-any), which has no compiled "
                   "module. struct-sdk-native %s has compiled wheels for this interpreter only if "
                   "the installer could pick one: glibc 2.28+ or musl 1.2+ on Linux, macOS 11+."
                   % (native, native))
        elif reason == "adapter_unavailable":
            return _result(
                "native_unavailable", "confirmed", reason,
                "The compiled struct-sdk-native %s module loaded, but its check of this interpreter's "
                "internal layout failed (adapter_unavailable), so capture is off. Telemetry still works."
                % (capture.get("native_version") or native),
                "Run this checker again. If adapter_unavailable remains, report it to Struct with this "
                "checker's --json output, which includes the interpreter's version and build.",
            )
        else:
            why = "struct-sdk-native %s is installed but its compiled module did not load (%s)." % (native, reason)
        too_old, unknown = (None, None) if native is None else _wheel_runtime(facts.get("python") or {})
        if too_old:
            return _result(
                "native_unavailable", "confirmed", reason,
                why + " %s, so no compiled wheel fits it and reinstalling picks the fallback again. "
                "Telemetry still works." % too_old[0],
                "To capture Observations, build and run the service on %s, reinstall its dependencies "
                "there, and run this checker again to confirm a compiled wheel." % too_old[1],
            )
        if native is not None and not _command_safe(native):
            return _result(
                "undetermined", "possible", "struct-sdk-native version %s" % native,
                why + " Its version isn't a valid version, so the checker can't name a matching reinstall.",
                "Reinstall struct-sdk from the package index with your dependency manager (%s) so it installs "
                "its own exact struct-sdk-native, then run this checker again." % upgrade_command(facts.get("manager") or "pip"),
            )
        reinstall = (
            "reinstall struct-sdk with your dependency manager (%s) so it installs its own exact "
            "struct-sdk-native, then run this checker again. Then restart the service."
            % upgrade_command(facts.get("manager") or "pip") if native is None else
            "reinstall struct-sdk-native %s with your dependency manager on the same OS, architecture "
            "and Python as production (%s), then run this checker again: it should show a compiled wheel. "
            "Then restart the service." % (native, _native_reinstall(native)))
        return _result(
            "native_unavailable", "confirmed" if capture else "likely", reason, why,
            ("If %s, no compiled wheel fits and reinstalling picks the fallback again: move to %s first. "
             "Otherwise: " % unknown if unknown else "")
            + (_upgrade(facts) if behind else reinstall[0].upper() + reinstall[1:]),
        )
    if capture.get("error"):
        return _result(
            "native_unavailable", "possible", capture.get("error"),
            "The native capability report could not be read.",
            _upgrade(facts) if behind else "Reinstall struct-sdk with your dependency manager and restart the service.",
        )

    # 3. Codes reported by Struct for a running process.
    key = facts.get("key")
    unknown_sdk = version_key(sdk) is None
    unknown_native = native is not None and version_key(native) is None
    if (unknown_sdk and reported in ("client_not_approved", "invalid_plan")) or (unknown_native and reported == "invalid_plan"):
        package, version = ("struct-sdk", sdk) if unknown_sdk else ("struct-sdk-native", native)
        return _result(
            "undetermined", "possible", "%s; %s version %s" % (reported, package, version),
            "The installed %s's version metadata isn't a valid version (shown as %s), so the checker can't "
            "tell whether the package pair is current or explains %s." % (package, version, reported),
            "Reinstall struct-sdk from the package index with your dependency manager (%s), restart the "
            "service, and run this checker again." % upgrade_command(facts.get("manager") or "pip"),
        )
    if reported == "client_not_approved":
        return _result(
            "permission_denied", "confirmed", reported,
            "Struct refused this SDK version for Observations. This is a version check, not a key permission; "
            "no access grant changes it.",
            _upgrade(facts) if behind else
            "Report it to Struct with this checker's --json output; struct-sdk %s should be approved." % sdk,
        )
    if key == "administrator_key" and reported in (None, "no_data_yet", "configuration_forbidden"):
        return _result(
            "permission_denied", "confirmed", reported or "administrator_key",
            "STRUCT_INGEST_KEY is the administrator key. Struct accepts neither telemetry nor Observation "
            "configuration reads from it, so 'struct observations verify' can show only no_data_yet.",
            "Create an SDK key for this service: '%s', store it as STRUCT_INGEST_KEY in place of the "
            "administrator key, then restart the service. %s" % (SDK_KEY_COMMAND, CONFIRM),
        )
    if key == "telemetry_only_ingest" and reported in (None, "no_data_yet", "configuration_forbidden"):
        return _result(
            "permission_denied", "confirmed", reported or "ingest_only_key",
            "STRUCT_INGEST_KEY is an ingest key made before signing: it sends telemetry but never reads "
            "Observation configuration, so the SDK does not ask for it.",
            "Create an SDK key for this service: '%s', store it as STRUCT_INGEST_KEY, then restart the "
            "service." % SDK_KEY_COMMAND,
        )
    if reported == "configuration_forbidden":
        return _result(
            "permission_denied", "confirmed", reported,
            "Struct refused a request for Observation configuration (HTTP 401 or 403). The configuration "
            "condition's code says why: http_401 or key_revoked means "
            "the key itself isn't accepted; api_key_scope_required means an API key lacks the "
            "observations:read scope; observation_configuration_not_permitted means the key may not read "
            "this exact service and environment, or is an administrator key (ak-) or an ingest key this "
            "Struct didn't sign; http_403 means the key may not read this service and environment; and "
            "client_not_approved means Struct refused this SDK version, not the key.",
            "Read that code in 'struct observations verify': in parentheses after configuration_forbidden "
            "under Process health issues, or processHealthIssues[].code with --json. For http_401, "
            "key_revoked or api_key_scope_required, create an SDK key, which has only the scopes the SDK "
            "needs ('%s'), and store it as STRUCT_INGEST_KEY. For observation_configuration_not_permitted, replace an administrator key "
            "(ak-) with such an SDK key; for any other key, add this service and environment as a selected "
            "pair on it in Settings → API Keys if it lacks them, or create an SDK key if it already has them. "
            "For http_403, add the selected pair the same way. For client_not_approved, run this checker "
            "again with --reported client_not_approved. Don't switch to an every-service key. Then restart "
            "the service. %s" % (SDK_KEY_COMMAND, CONFIRM),
        )
    old_plans = native is not None and older(native, PLAN_NATIVE) is True
    if reported == "invalid_plan" or (old_plans and reported is None):
        if old_plans:
            return _result(
                "plan_incompatible", "likely", reported,
                "struct-sdk-native %s refuses current Observation definitions with invalid_plan; "
                "struct-sdk-native %s and later read them. Telemetry is unaffected." % (native, PLAN_NATIVE),
                _upgrade(facts) + " If invalid_plan remains on the upgraded pair, report the Observation ID and code to Struct.",
            )
        if behind:
            return _result(
                "plan_incompatible", "possible", reported,
                "Native code refused the Observation's plan. struct-sdk %s / struct-sdk-native %s is older "
                "than the newest verified pair (%s / %s), which may explain it, but this is not confirmed."
                % (sdk, native, VERIFIED_SDK, VERIFIED_NATIVE),
                _upgrade(facts) + " If invalid_plan remains on the upgraded pair, report the Observation ID and code to Struct.",
            )
        return _result(
            "plan_incompatible", "likely", reported,
            "Native code refused the Observation's plan on a current package pair, so the installed "
            "versions don't explain it.",
            "Report the Observation ID, the invalid_plan code and this checker's --json output to Struct. "
            "Don't change package versions or key grants for it.",
        )
    if reported == "no_data_yet":
        service = facts.get("service") or {}
        identity = "service.name=%s, deployment.environment.name=%s" % (
            service.get("name") or "(set in code)", service.get("environment") or "(set in code)")
        if facts.get("observations_env") == "off":
            return _result(
                "no_matching_process", "likely", reported,
                "STRUCT_OBSERVATIONS in this shell switches Observations off, so the process sends telemetry "
                "but doesn't fetch the configuration, unless its code passes observations=True to "
                "struct.init(), which overrides the switch.",
                "Remove STRUCT_OBSERVATIONS (and any observations=False passed to struct.init()), restart "
                "the service, and send one new request through the observed code.",
            )
        if service_telemetry == "absent":
            return _result(
                "no_matching_process", "possible", reported,
                "No spans arrived from the scope's exact service and environment. Either no running process "
                "matches it, a matching process has been idle or sends only logs, which fetches the "
                "configuration without sending spans, or a matching process's code passes observations=False "
                "to struct.init(), so it never fetches it. From this shell's settings the process reports %s."
                % identity,
                "Send one new request that runs the observed function, then re-run 'struct observations "
                "verify <scope-id> --since 15m'. If it still shows no_data_yet and no spans arrive from that "
                "service and environment, check that the service's STRUCT_INGEST_KEY is a key this Struct "
                "issued (Struct drops telemetry sent with any other key) and that its struct.init() call "
                "doesn't pass observations=False. Only then make the service report the scope's exact "
                "service name and environment, and restart it.",
            )
        if service_telemetry == "seen":
            return _result(
                "absent_traffic", "possible", reported,
                "Spans from the scope's exact service and environment were seen, but a current matching "
                "process is not confirmed: they may come from a process that has since stopped. Either the "
                "observed code has not run since a matching process fetched the configuration, its code "
                "passes observations=False to struct.init() so it doesn't fetch it, or the running "
                "deployment reports another service name or environment. From this shell's settings the "
                "process reports %s." % identity,
                "Send one new request that runs the observed function, then re-run "
                "'struct observations verify <scope-id> --since 15m'. If it still shows no_data_yet, check "
                "that the running deployment reports the scope's exact service name and environment, then "
                "check its struct.init() call for observations=False.",
            )
        return _result(
            "undetermined", "possible", reported,
            "no_data_yet means either no process matches the scope or the observed code has not run.",
            "Count the last hour's spans from the scope's exact service and environment with 'struct "
            "telemetry query', filtering on service.name and resource.deployment.environment.name (the "
            "Python SDK docs show the command). Re-run this checker with --service-telemetry seen if the "
            "count is above zero, or absent if it is zero.",
        )

    # 4. Nothing found: ready only once the import and capture were confirmed in this environment.
    if not (sdk_import.get("ok") is True and capture.get("available") is True):
        skipped = not probe_facts.get("ran") and "metadata-only" in (probe_facts.get("error") or "")
        return _result(
            "undetermined", "possible", probe_facts.get("error") or reported,
            "The installed versions look matched, but the checker could not confirm that struct_sdk "
            "imports and native capture is available.",
            "Run this checker again without --metadata-only." if skipped else
            "Run 'python -c \"import struct_sdk\"' with the service's interpreter, and report its output "
            "with this checker's --json output to Struct.",
        )
    if unchecked:
        return _result(
            "undetermined", "possible", "; ".join(unchecked),
            "struct_sdk imports and capture is available, but the checker could not evaluate: %s."
            % "; ".join(unchecked),
            "Reinstall with your dependency manager so it resolves struct-sdk's own requirements (%s), then "
            "run this checker again. If it still can't evaluate them, report its --json output to Struct."
            % upgrade_command(facts.get("manager") or "pip"),
        )
    if behind:
        return _result(
            "ready", "likely", reported,
            "The packages import and capture is available, but struct-sdk %s is older than the newest "
            "verified pair (%s / %s)." % (sdk, VERIFIED_SDK, VERIFIED_NATIVE) + PATH_NOTE,
            _upgrade(facts),
        )
    return _result(
        "ready", "confirmed", reported,
        "struct-sdk %s, struct-sdk-native %s and OpenTelemetry %s are a matched set and capture is available."
        % (sdk, native, otel_sdk or "(not installed)") + PATH_NOTE,
        "Restart the service if it predates this install. " + CONFIRM,
    )


# --- Output ---------------------------------------------------------------------------------


def report(facts: Dict[str, Any], diagnosis: Dict[str, Any], include_error_text: bool = False) -> Dict[str, Any]:
    """The printed result. Error text, which may contain file paths, is left out unless asked for."""
    shown = {key: value for key, value in facts.items() if key != "error_text" or include_error_text}
    return {"checker_version": CHECKER_VERSION, **diagnosis, "facts": shown}


def text(result: Dict[str, Any]) -> str:
    facts = result["facts"]
    python, packages = facts["python"], facts["packages"]
    probe_facts = facts.get("probe") or {}
    capture = probe_facts.get("capture") or {}
    tags = facts.get("native_wheel_tags") or []
    build = "fallback wheel (no compiled module)" if tags and all(t.endswith("-none-any") for t in tags) else (
        "compiled wheel %s" % tags[0] if tags else "wheel tag unknown")
    if capture.get("available") is not None:
        capture_text = "available" if capture["available"] else "unavailable (%s)" % capture.get("reason")
    else:
        capture_text = "not checked (%s)" % (capture.get("error") or probe_facts.get("error") or "no report")
    sdk_import = probe_facts.get("sdk_import") or {}
    import_text = {True: "ok", False: "failed"}.get(sdk_import.get("ok"), "not checked")
    native_requirement = next(
        (r.split("struct-sdk-native", 1)[1] for r in facts.get("sdk_requires") or [] if r.startswith("struct-sdk-native")),
        None,
    )
    lines = [
        "Struct Python check %s (verified pair: struct-sdk %s with struct-sdk-native %s)"
        % (result["checker_version"], VERIFIED_SDK, VERIFIED_NATIVE),
        "",
        "Verdict:   %s (%s)" % (result["verdict"], result["certainty"]),
    ]
    if result.get("reason"):
        lines.append("Reason:    %s" % result["reason"])
    lines += [
        "Why:       %s" % result["why"],
        "Next step: %s" % result["recovery"],
        "",
        "Python:        %s %s, %s, %s %s%s%s" % (
            python["implementation"], python["version"], python.get("soabi") or python.get("cache_tag"),
            python["platform"], python["machine"], ", %s" % python["libc"] if python.get("libc") else "",
            ", free-threaded" if python.get("free_threaded") else ""),
        "struct-sdk:    %s (requires struct-sdk-native %s); import %s" % (
            packages.get("struct-sdk") or "not installed", native_requirement or "-", import_text),
        "native:        %s, %s; capture %s" % (
            "struct-sdk-native %s" % packages["struct-sdk-native"] if packages.get("struct-sdk-native") else "struct-sdk-native not installed",
            build, capture_text),
        "OpenTelemetry: " + ", ".join(
            "%s %s" % (name.replace("opentelemetry-", ""), packages.get(name) or "-")
            for name in PACKAGES if name.startswith("opentelemetry-")),
        "Key:           STRUCT_INGEST_KEY %s" % {
            "not_set": "not set in this shell", "signed_ingest": "is a signed ingest key",
            "telemetry_only_ingest": "is a telemetry-only ingest key", "api_key": "is an API key",
            "administrator_key": "is the administrator key", "unrecognized": "has an unrecognized format"}.get(facts.get("key"), "unknown"),
    ]
    if facts.get("startup_hook") == "ran":
        lines.append(
            "Startup:       OpenTelemetry's auto-instrumentation hook on PYTHONPATH ran before this checker "
            "and may have started an SDK that contacted Struct; the checker restarted without it. Next time, "
            "start the checker with OTEL_PYTHON_DISTRO=none OTEL_PYTHON_CONFIGURATOR=none.")
    if "error_text" in facts:
        lines += ["", "Error text, as raised (--include-error-text). It may contain file paths, names or "
                      "keys; review it before sharing:"]
        lines += ["  %s: %s" % (where, message) for where, message in sorted(facts["error_text"].items())] or ["  (none)"]
    return "\n".join(lines)


class _Parser(argparse.ArgumentParser):
    def error(self, message: str) -> "NoReturn":
        """A usage error that names the argument and the problem, never the value given: the text
        before the first `: ` (and for an argument, its problem up to any quoted value)."""
        parts = message.split(": ")
        if message.startswith("argument ") and len(parts) > 1:
            parts = [parts[0], parts[1].split("'")[0].split('"')[0].strip()]
        super().error(": ".join(part for part in parts[:2 if message.startswith("argument ") else 1] if part))


def main(argv: Optional[List[str]] = None) -> int:
    parser = _Parser(
        prog="struct-python-check.py",
        description="Check this Python environment for Struct SDK, native runtime and OpenTelemetry mismatches.",
    )
    parser.add_argument("--reported", choices=REPORTED,
                        help="a code Struct reported for this service, e.g. from 'struct observations verify'")
    parser.add_argument("--service-telemetry", choices=("seen", "absent"),
                        help="with --reported no_data_yet: whether telemetry from the scope's exact service "
                             "and environment arrived")
    parser.add_argument("--metadata-only", action="store_true",
                        help="read package metadata only; don't import struct_sdk in a child process")
    parser.add_argument("--json", action="store_true", help="print one JSON object")
    parser.add_argument("--include-error-text", action="store_true",
                        help="also print each error's own text, which may contain file paths and names")
    args = parser.parse_args(argv)
    facts = collect(run_probe=not args.metadata_only)
    result = report(facts, diagnose(facts, args.reported, args.service_telemetry), args.include_error_text)
    print(json.dumps(result, indent=2, sort_keys=True) if args.json else text(result))
    return 0 if result["verdict"] == "ready" else 1


if __name__ == "__main__":
    sys.exit(main())
