"""Full-app mode leaves Django alone until its settings exist.

OpenTelemetry's Django instrumentor reads the app's settings when it is turned on and, when they
are not there yet, configures Django with empty settings. The app's own settings are then ignored
and every request fails. Django's generated manage.py and wsgi.py name the settings module only
once the app starts, after a zero-code start or an early struct.init() already ran, so Struct
skips Django then and shows one UserWarning saying how to fix it: the app has usually not set up
logging by then, so a log record would reach no one. Each test runs a real Django app in a fresh
process; nothing leaves the machine.

The module skips without Django. CI runs it in the `django` dependency group with
STRUCT_DJANGO_REQUIRED=1, which turns the skip into a failure:
`uv run --no-default-groups --group django pytest tests/test_django_settings.py`. Django stays out
of the shared groups, where every other full-app test would show this hint.
"""

from __future__ import annotations

import contextlib
import http.client
import io
import json
import logging
import os
import select
import signal
import socket
import subprocess
import sys
import threading
import time
import warnings
from collections.abc import Callable
from pathlib import Path
from typing import IO, Any

import pytest

if os.environ.get("STRUCT_DJANGO_REQUIRED") != "1":
    pytest.importorskip("django")
    pytest.importorskip("opentelemetry.instrumentation.django")

from ._loopback import LoopbackServer  # noqa: E402
from .test_full_app_mode import _QUIET_THIRD_PARTY_IMPORTS, _OtlpReceiver  # noqa: E402

APP = Path(__file__).with_name("django_settings_app.py")
HINT = (
    "UserWarning: Struct records no Django spans in this process: DJANGO_SETTINGS_MODULE was not set "
    "when Struct started, and turning on Django tracing then would replace the app's settings with "
    "empty ones. Set DJANGO_SETTINGS_MODULE in the process environment before the app starts. If "
    "this app doesn't use Django, add django to OTEL_PYTHON_DISABLED_INSTRUMENTATIONS to stop this "
    "warning."
)


def _command(receiver: _OtlpReceiver, *, zero_code: bool, **extra: str) -> tuple[list[str], dict[str, str]]:
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("OTEL_", "STRUCT_", "DJANGO_", "DD_"))}
    env.update(_QUIET_THIRD_PARTY_IMPORTS)
    env.update(extra)
    command = [sys.executable, str(APP)]
    if zero_code:
        env.update(
            OTEL_PYTHON_DISTRO="struct",
            OTEL_SERVICE_NAME="django-app",
            STRUCT_INGEST_KEY="pk-test",
            STRUCT_INGEST_URL=receiver.endpoint,
        )
        command = [os.path.join(os.path.dirname(sys.executable), "opentelemetry-instrument"), *command]
    else:
        env.update(STRUCT_IN_CODE="1", STRUCT_ENDPOINT=receiver.endpoint)
    return command, env


def _run(
    receiver: _OtlpReceiver, stderr: int | IO[bytes] = subprocess.PIPE, /, *, zero_code: bool, **extra: str
) -> subprocess.CompletedProcess[str]:
    command, env = _command(receiver, zero_code=zero_code, **extra)
    try:
        # From the app's directory, as Django apps start: opentelemetry-instrument puts it on the path.
        return subprocess.run(command, env=env, stdout=subprocess.PIPE, stderr=stderr, text=True, timeout=60,
                              cwd=APP.parent)
    finally:
        receiver.server.shutdown()


def _response(result: subprocess.CompletedProcess[str]) -> dict[str, object]:
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout.strip().splitlines()[-1])


def _django_spans(receiver: _OtlpReceiver) -> list[str]:
    return [s.name for s in receiver.spans if s.name.startswith("GET")]


def _assert_the_app_works_and_the_rest_is_recorded(
    result: subprocess.CompletedProcess[str], receiver: _OtlpReceiver
) -> None:
    assert _response(result) == {"status": 200, "body": "hello from django"}
    (span,) = receiver.spans
    assert (span.kind, span.name) == (span.SPAN_KIND_CLIENT, "GET")
    assert [log.body.string_value for log in receiver.logs if not log.event_name] == ["calling downstream"]


@pytest.mark.parametrize("log", ["0", "1"], ids=["no-logging", "logging-set-up"])
@pytest.mark.parametrize("zero_code", [True, False], ids=["zero-code", "init-in-code"])
def test_settings_the_app_names_after_struct_starts_are_kept(zero_code: bool, log: str) -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=zero_code, STRUCT_LOG=log)
    assert _response(result) == {"status": 200, "body": "hello from django"}
    assert _django_spans(receiver) == []
    lines = result.stderr.splitlines()
    assert len([line for line in lines if line.endswith(HINT)]) == 1
    assert result.stderr.count("Struct records no Django spans") == 1
    assert "INFO:struct_sdk.auto:Auto-instrumented: django" not in lines


@pytest.mark.parametrize(("option", "hints"), [("", 0), ("--noreload", 1)], ids=["reload", "noreload"])
@pytest.mark.parametrize("zero_code", [True, False], ids=["zero-code", "init-in-code"])
def test_the_development_server_shows_the_hint_only_if_its_requests_go_untraced(
    zero_code: bool, option: str, hints: int, tmp_path: Path
) -> None:
    # With reload, the server's first process starts a second one to answer requests. That one gets
    # the variable the app has set by then.
    receiver = _OtlpReceiver()
    command, env = _command(receiver, zero_code=zero_code)
    with socket.socket() as free:
        free.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{free.getsockname()[1]}"
    with (tmp_path / "console.txt").open("w+") as console:
        server = subprocess.Popen([*command, "runserver", address, *option.split()], env=env, cwd=APP.parent,
                                  stdout=console, stderr=console, start_new_session=True)
        try:
            deadline = time.monotonic() + 60
            while True:
                try:
                    request = http.client.HTTPConnection(address, timeout=10)
                    request.request("GET", "/hello")
                    body = request.getresponse().read()
                    break
                except OSError:
                    assert server.poll() is None and time.monotonic() < deadline
                    time.sleep(0.1)
            while not hints and not _django_spans(receiver) and time.monotonic() < deadline:
                time.sleep(0.1)
        finally:
            if server.poll() is None:
                os.killpg(server.pid, signal.SIGTERM)
                server.wait(30)
            receiver.server.shutdown()
        console.seek(0)
        shown = console.read()
    assert body == b"hello from django"
    assert _django_spans(receiver) == ([] if hints else ["GET hello"])
    assert shown.count("Struct records no Django spans") == hints


@pytest.mark.parametrize(
    ("command", "env", "only_launches"),
    [
        ("manage.py runserver_plus", {}, True),
        ("manage.py runserver_plus --noreload", {}, False),
        ("manage.py runserver_plus", {"WERKZEUG_RUN_MAIN": "true"}, False),
        ("manage.py migrate", {}, False),
        ("/venv/bin/django-admin runserver --settings=mysite.settings", {}, True),
        ("-m django runserver --settings=mysite.settings", {}, True),
        ("/venv/bin/ddtrace-run gunicorn mysite.wsgi", {}, True),
        ("/venv/bin/gunicorn mysite.wsgi", {}, False),
        # The app's own module can have the same name as Django's command.
        ("/venv/bin/gunicorn runserver", {}, False),
        ("/venv/bin/gunicorn -c gunicorn.conf.py runserver", {}, False),
        ("-m gunicorn runserver", {}, False),
    ],
)
def test_a_process_that_only_launches_the_app_is_known_by_its_command(
    monkeypatch: pytest.MonkeyPatch, command: str, env: dict[str, str], only_launches: bool
) -> None:
    from struct_sdk import _auto

    arguments = command.split()
    monkeypatch.setattr(sys, "orig_argv", [sys.executable, *arguments])
    if arguments[0] == "-m":
        # A zero-code start comes before Python puts the module's path here.
        arguments[:2] = ["-m"]
    monkeypatch.setattr(sys, "argv", arguments)
    for name in ("RUN_MAIN", "WERKZEUG_RUN_MAIN"):
        monkeypatch.delenv(name, raising=False)
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    assert _auto._only_launches_the_app() is only_launches


def test_ddtrace_run_leaves_the_hint_to_the_app_it_runs(tmp_path: Path) -> None:
    # Struct also starts in ddtrace-run itself, a Python script that then runs the app in its place.
    launcher = tmp_path / "ddtrace-run"
    launcher.write_text(f"#!{sys.executable}\nimport os, sys\nos.execv(sys.argv[1], sys.argv[1:])\n")
    launcher.chmod(0o755)
    receiver = _OtlpReceiver()
    (instrument, *app), env = _command(receiver, zero_code=True)
    try:
        result = subprocess.run([instrument, str(launcher), *app], env=env, capture_output=True, text=True,
                                timeout=60, cwd=APP.parent)
    finally:
        receiver.server.shutdown()
    assert _response(result) == {"status": 200, "body": "hello from django"}
    assert result.stderr.count("Struct records no Django spans") == 1


@pytest.mark.parametrize("zero_code", [True, False], ids=["zero-code", "init-in-code"])
def test_a_hint_raised_as_an_error_skips_only_django_and_never_breaks_init(zero_code: bool) -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=zero_code, STRUCT_LOG="1", PYTHONWARNINGS="error::UserWarning")
    assert _response(result) == {"status": 200, "body": "hello from django"}
    assert _django_spans(receiver) == []
    if not zero_code:
        # Zero-code starts before the app adds its log handler.
        lines = result.stderr.splitlines()
        assert "INFO:struct_sdk.auto:Auto-instrumented: requests" in lines
        assert [line for line in lines if line.startswith("INFO:struct_sdk:Struct SDK initialized: ")]


def test_a_warnings_hook_that_exits_costs_only_the_hint() -> None:
    receiver, downstream = _OtlpReceiver(), LoopbackServer(record=False)
    try:
        result = _run(receiver, zero_code=False, STRUCT_EXIT_ON_WARNING="1", STRUCT_DOWNSTREAM=downstream.url)
    finally:
        downstream.close()
    _assert_the_app_works_and_the_rest_is_recorded(result, receiver)


@pytest.mark.parametrize("stderr", ["full-device", "file-size-limit", "unread-pipe"])
@pytest.mark.parametrize(
    ("zero_code", "default_signals"),
    [(True, "0"), (False, "0"), (False, "1")],
    ids=["zero-code", "init-in-code", "init-in-code-with-default-signals"],
)
def test_a_stderr_that_refuses_the_hint_leaves_the_exit_status_alone(
    zero_code: bool, default_signals: str, stderr: str, tmp_path: Path
) -> None:
    # Python exits with status 120 when text that stderr refused is still waiting at the end. It also
    # ignores the signals that such a write sends; their default action ends the process.
    console = tmp_path / "console.txt"
    file: IO[bytes]
    if stderr == "full-device":
        if not os.path.exists("/dev/full"):
            pytest.skip("this system has no device that refuses every write")
        file = open("/dev/full", "wb")
    elif stderr == "file-size-limit":
        file = console.open("wb")
    else:
        reader, writer = os.pipe()
        os.close(reader)
        file = os.fdopen(writer, "wb")
    receiver, downstream = _OtlpReceiver(), LoopbackServer(record=False)
    command, env = _command(receiver, zero_code=zero_code, STRUCT_DOWNSTREAM=downstream.url,
                            STRUCT_DEFAULT_SIGNALS=default_signals)
    if stderr == "file-size-limit":
        command = ["sh", "-c", 'ulimit -f 0 && exec "$@"', "sh", *command]
    try:
        with file:
            result = subprocess.run(command, env=env, stdout=subprocess.PIPE, stderr=file, text=True, timeout=60,
                                    cwd=APP.parent)
    finally:
        downstream.close()
        receiver.server.shutdown()
    _assert_the_app_works_and_the_rest_is_recorded(result, receiver)
    assert not console.exists() or console.read_bytes() == b""


@pytest.mark.parametrize("encoding", ["utf-16", "utf-8-sig"])
def test_a_stream_that_marks_where_its_text_starts_stays_readable(encoding: str, tmp_path: Path) -> None:
    console = tmp_path / "console.txt"
    receiver, downstream = _OtlpReceiver(), LoopbackServer(record=False)
    try:
        result = _run(receiver, zero_code=False, STRUCT_STDERR_ENCODING=encoding, STRUCT_STDERR_FILE=str(console),
                      STRUCT_DOWNSTREAM=downstream.url)
    finally:
        downstream.close()
    _assert_the_app_works_and_the_rest_is_recorded(result, receiver)
    text = console.read_text(encoding=encoding)
    before, hint, after = text.splitlines()
    assert (before, after) == ("app: Struct is starting…", "app: Struct has started…")
    assert hint.endswith(HINT)
    # The mark at the start is not part of the text. Another one would be.
    assert "\ufeff" not in text


def _full_pipe() -> tuple[int, int, int]:
    """A pipe that takes nothing more until someone reads from it: its reader, its writer and its size."""
    reader, writer = os.pipe()
    os.set_blocking(writer, False)
    size = 0
    with contextlib.suppress(BlockingIOError):
        while True:
            size += os.write(writer, b"." * 4096)
    os.set_blocking(writer, True)
    return reader, writer, size


@pytest.mark.parametrize("zero_code", [True, False], ids=["zero-code", "init-in-code"])
def test_a_full_stderr_that_nobody_reads_never_stops_the_app(zero_code: bool) -> None:
    receiver, downstream = _OtlpReceiver(), LoopbackServer(record=False)
    reader, writer, _ = _full_pipe()
    try:
        result = _run(receiver, writer, zero_code=zero_code, STRUCT_DOWNSTREAM=downstream.url)
    finally:
        downstream.close()
        os.close(reader)
        os.close(writer)
    _assert_the_app_works_and_the_rest_is_recorded(result, receiver)


@pytest.mark.parametrize(
    ("zero_code", "after_check"),
    [(True, ""), (False, "leave"), (False, "fill")],
    ids=["zero-code-while-the-app-runs", "between-the-check-and-the-write", "during-the-write"],
)
def test_a_reader_that_leaves_never_ends_an_app_with_default_signals(zero_code: bool, after_check: str) -> None:
    receiver, downstream = _OtlpReceiver(), LoopbackServer(record=False)
    reader, writer = _full_pipe()[:2] if zero_code else os.pipe()
    command, env = _command(receiver, zero_code=zero_code, STRUCT_DEFAULT_SIGNALS="1", STRUCT_STDERR_READER=str(reader),
                            STRUCT_AFTER_CHECK=after_check, STRUCT_DOWNSTREAM=downstream.url)
    app = subprocess.Popen(command, env=env, cwd=APP.parent, stdout=subprocess.PIPE, stderr=writer, text=True,
                           pass_fds=(reader,))
    # Now only the app has the reader, and closes it at that moment.
    os.close(reader)
    os.close(writer)
    try:
        output, _ = app.communicate(timeout=60)
    finally:
        app.kill()
        downstream.close()
        receiver.server.shutdown()
    result = subprocess.CompletedProcess(command, app.returncode, output, "")
    _assert_the_app_works_and_the_rest_is_recorded(result, receiver)


@pytest.mark.parametrize(
    ("filled", "written_later"), [("before-the-check", b""), ("after-the-check", b"the hint")]
)
def test_a_full_stderr_holds_startup_up_only_briefly_and_the_hint_lands_nowhere_else(
    filled: str, written_later: bytes, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    from struct_sdk import _auto

    if filled == "after-the-check":
        # Another process can fill the pipe between Struct's check for room and its write.
        monkeypatch.delattr(select, "poll")
    reader, writer, size = _full_pipe()
    with open(reader, "rb", buffering=0) as console, open(writer, "wb", buffering=0) as stderr:
        startup = threading.Thread(target=_auto._write_or_move_on, args=(stderr, b"the hint"), daemon=True)
        startup.start()
        startup.join(5)
        assert not startup.is_alive()
        # An app can close stderr and open a file of its own, which then gets the same number.
        with (tmp_path / "data").open("wb") as data:
            os.dup2(data.fileno(), stderr.fileno())
        still_writing = [thread for thread in threading.enumerate() if thread.name == "struct-sdk-warning"]
        shown = console.readall()
        for thread in still_writing:
            thread.join(5)
    assert len(still_writing) == (1 if written_later else 0)
    assert shown == b"." * size + written_later
    assert (tmp_path / "data").read_bytes() == b""


def test_a_pipe_whose_reader_has_gone_gets_no_write() -> None:
    # On macOS, unlike on Linux, a thread can't hold back the signal that such a write sends.
    from struct_sdk import _auto

    written: list[bytes] = []

    class Stderr(io.FileIO):
        def write(self, data: Any) -> int:
            written.append(data)
            return len(data)

    reader, writer = os.pipe()
    os.close(reader)
    with Stderr(writer, "w") as stderr:
        _auto._write_or_move_on(stderr, b"the hint")
    assert written == []


def test_an_app_that_shares_its_thread_with_struct_keeps_its_signals(monkeypatch: pytest.MonkeyPatch) -> None:
    from struct_sdk import _auto

    class GreenThread:
        """Like gevent's, which run inside the app's own thread."""

        def __init__(self, target: Callable[[], None], **_: Any) -> None:
            self.start = target

        def join(self, timeout: float) -> None:
            pass

    reader, writer = os.pipe()
    blocked: set[int] = set()
    received: list[int] = []

    class Stderr(io.FileIO):
        def write(self, data: Any) -> int:
            blocked.update(signal.pthread_sigmask(signal.SIG_BLOCK, []))
            os.close(reader)
            return super().write(data)

    monkeypatch.setattr(threading, "Thread", GreenThread)
    before = signal.pthread_sigmask(signal.SIG_BLOCK, [])
    action = signal.signal(signal.SIGPIPE, lambda number, _: received.append(number))
    try:
        with Stderr(writer, "w") as stderr:
            _auto._write_or_move_on(stderr, b"the hint")
    finally:
        signal.signal(signal.SIGPIPE, action)
    assert blocked >= {signal.SIGPIPE, signal.SIGTTOU, signal.SIGXFSZ}
    assert signal.pthread_sigmask(signal.SIG_BLOCK, []) == before
    assert received == []


@pytest.mark.parametrize(
    ("filters", "printed"),
    [
        ([], True),
        ([("ignore",)], False),
        ([("error", "", UserWarning)], False),
        ([("ignore", "Struct records no Django")], False),
        ([("ignore", "", Warning, r"struct_sdk\.")], False),
        ([("ignore", "Something else")], True),
        ([("ignore", "", DeprecationWarning)], True),
        ([("ignore", "", Warning, "another_module")], True),
        ([("ignore",), ("always", "", UserWarning)], True),
        ([("ignore", "", Warning, "", "the hint's line")], False),
        ([("error", "", Warning, "", "the hint's line")], False),
        ([("ignore",), ("always", "", Warning, "", "the hint's line")], True),
        ([("ignore", "", Warning, "", "another line")], True),
        ([("error", "", Warning, "", "another line")], True),
        ([("ignore",), ("always", "", Warning, "", "another line")], False),
    ],
)
def test_the_hint_is_printed_exactly_when_python_would_print_it(
    filters: list[tuple[Any, ...]], printed: bool, tmp_path: Path
) -> None:
    # Struct writes the hint to stderr's file itself, so it applies the app's filters itself too.
    from struct_sdk import _auto

    text, show_hint = _auto._DJANGO_SETTINGS_MISSING, _auto._warn_once.__wrapped__

    def outcome(warn: Callable[[], None], filters: list[tuple[Any, ...]]) -> tuple[bool, list[Any]]:
        raised = False
        with warnings.catch_warnings(record=True) as shown:
            warnings.resetwarnings()
            for arguments in filters:
                warnings.filterwarnings(*arguments)
            try:
                warn()
            except UserWarning:
                raised = True
        return raised, [(str(w.message), w.category, w.filename, w.lineno) for w in shown]

    # pytest's own stderr is a stream like one that an app puts there.
    with (tmp_path / "console.txt").open("w") as console, contextlib.redirect_stderr(console):
        _, [(*_, line)] = outcome(lambda: show_hint(text), [])
        lines = {"the hint's line": line, "another line": line + 1}
        filters = [tuple(lines.get(argument, argument) for argument in arguments) for arguments in filters]
        struct = outcome(lambda: show_hint(text), filters)
        python = outcome(
            lambda: warnings.warn_explicit(text, UserWarning, _auto.__file__, line, _auto.__name__), filters
        )
    assert struct == python
    assert bool(python[1]) is printed


def test_a_log_that_captures_warnings_gets_the_hint(caplog: pytest.LogCaptureFixture, tmp_path: Path) -> None:
    from struct_sdk import _auto

    console = tmp_path / "console.txt"
    with console.open("w") as stderr, contextlib.redirect_stderr(stderr):
        logging.captureWarnings(True)
        try:
            _auto._warn_once.__wrapped__(_auto._DJANGO_SETTINGS_MISSING)
        finally:
            logging.captureWarnings(False)
    (record,) = caplog.records
    assert (record.name, record.getMessage().strip().endswith(HINT)) == ("py.warnings", True)
    assert console.read_text() == ""


def test_a_stream_the_app_put_in_stderr_gets_the_hint() -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=False, STRUCT_OWN_STDERR="1")
    assert _response(result) == {"status": 200, "body": "hello from django"}
    (line,) = [line for line in result.stderr.splitlines() if line.endswith(HINT)]
    assert line.startswith("app: ")


@pytest.mark.parametrize("zero_code", [True, False], ids=["zero-code", "init-in-code"])
def test_settings_named_in_the_environment_get_django_spans(zero_code: bool) -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=zero_code, STRUCT_LOG="1",
                  DJANGO_SETTINGS_MODULE="django_settings_app")
    assert _response(result) == {"status": 200, "body": "hello from django"}
    assert _django_spans(receiver) == ["GET hello"]
    assert "Struct records no Django spans" not in result.stderr


def test_settings_configured_in_code_before_init_get_django_spans() -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=False, STRUCT_LOG="1", STRUCT_CONFIGURE_SETTINGS="1")
    assert _response(result) == {
        "status": 200,
        "body": "hello from django",
        "secret_key": "synthetic-test-secret-key-configured-in-code",
    }
    server = [s.name for s in receiver.spans if s.kind == s.SPAN_KIND_SERVER]
    assert server == ["GET hello"]
    assert "Struct records no Django spans" not in result.stderr
    assert "INFO:struct_sdk.auto:Auto-instrumented: django" in result.stderr.splitlines()


@pytest.mark.parametrize(
    ("setting", "said"),
    [
        ({"OTEL_PYTHON_DISABLED_INSTRUMENTATIONS": "django"}, None),
        ({"STRUCT_DDTRACE_OWNS_DJANGO": "1"},
         "INFO:struct_sdk.auto:Struct left django to Datadog ddtrace, which instruments them or the "
         "clients above them, to avoid duplicate spans and conflicting trace headers."),
    ],
    ids=["turned-off", "left-to-ddtrace"],
)
def test_django_struct_would_not_instrument_gets_no_hint(setting: dict[str, str], said: str | None) -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=False, STRUCT_LOG="1", **setting)
    assert _response(result) == {"status": 200, "body": "hello from django"}
    assert "Struct records no Django spans" not in result.stderr
    if said is not None:
        assert said in result.stderr.splitlines()


def test_a_failing_settings_check_skips_only_django_and_never_breaks_init() -> None:
    receiver = _OtlpReceiver()
    result = _run(receiver, zero_code=False, STRUCT_LOG="1", STRUCT_FAIL_SETTINGS_CHECK="1")
    assert _response(result) == {"status": 200, "body": "hello from django"}
    lines = result.stderr.splitlines()
    assert "INFO:struct_sdk:Struct SDK initialized: service=django-app endpoint=" + receiver.endpoint + " content_capture=none" in lines
    assert "INFO:struct_sdk.auto:Auto-instrumented: requests" in lines
    assert not [line for line in lines if line.startswith(("WARNING", "ERROR"))]
    assert _django_spans(receiver) == []
