"""A Django app for test_django_settings.py that names its settings module itself, as Django's
generated manage.py and wsgi.py do: os.environ.setdefault("DJANGO_SETTINGS_MODULE", ...) runs only
once the app starts, after a zero-code start or an early struct.init() already ran. It serves one
request and prints its status and body as JSON, or hands arguments such as runserver to Django as
manage.py does. This module is also the settings module.

STRUCT_IN_CODE=1 calls struct.init() first; STRUCT_CONFIGURE_SETTINGS=1 instead configures the
settings with settings.configure() before that, leaves DJANGO_SETTINGS_MODULE unset and also
prints the SECRET_KEY in effect; STRUCT_LOG=1 prints Struct's log records to stderr;
STRUCT_FAIL_SETTINGS_CHECK=1 makes Struct's settings check raise; STRUCT_DDTRACE_OWNS_DJANGO=1 makes
Struct see a Datadog ddtrace that patched Django; STRUCT_EXIT_ON_WARNING=1 installs a warnings hook
that exits; STRUCT_OWN_STDERR=1 puts a stream in sys.stderr that starts each text with "app: ";
STRUCT_STDERR_ENCODING puts an ordinary stream with that encoding there, on the file STRUCT_STDERR_FILE
names, and writes a line to it before and after Struct starts; STRUCT_DEFAULT_SIGNALS=1 lets a write
that is refused end the process; STRUCT_STDERR_READER is the descriptor of stderr's only reader, which
the app closes once Struct has started, or with STRUCT_AFTER_CHECK=leave right after Struct has checked
stderr for room; STRUCT_AFTER_CHECK=fill takes that room right after the check; STRUCT_DOWNSTREAM names
a URL the app logs about and then calls after its request."""

import os
import sys

DEBUG = False
ALLOWED_HOSTS = ["*"]
ROOT_URLCONF = "django_settings_app"
SECRET_KEY = "synthetic-test-secret-key-for-a-local-django-app"
CONFIGURED_SECRET_KEY = "synthetic-test-secret-key-configured-in-code"
MIDDLEWARE: list[str] = []
INSTALLED_APPS: list[str] = []
DATABASES: dict[str, dict[str, str]] = {}
USE_TZ = True


def hello(request):
    from django.http import HttpResponse

    return HttpResponse("hello from django")


def _urlpatterns():
    from django.urls import path

    return [path("hello", hello)]


if __name__ != "__main__":
    urlpatterns = _urlpatterns()


class _OwnStderr:
    def __init__(self, stream):
        self._stream = stream

    def __getattr__(self, name):
        return getattr(self._stream, name)

    def write(self, text):
        return self._stream.write(f"app: {text}")


def _after_struct_checks_stderr(change) -> None:
    import select

    real_poll = select.poll

    class Poll:
        def __init__(self):
            self._poll = real_poll()
            self.register = self._poll.register

        def poll(self, timeout=None):
            select.poll = real_poll
            ready = self._poll.poll(timeout)
            change()
            return ready

    setattr(select, "poll", Poll)


def _fill_stderr() -> None:
    os.set_blocking(2, False)
    try:
        while True:
            os.write(2, b"." * 4096)
    except BlockingIOError:
        os.set_blocking(2, True)


def main() -> None:
    import io
    import json
    import logging

    if os.environ.get("STRUCT_LOG") == "1":
        handler = logging.StreamHandler(sys.stderr)
        handler.setFormatter(logging.Formatter("%(levelname)s:%(name)s:%(message)s"))
        logging.getLogger("struct_sdk").addHandler(handler)
        logging.getLogger("struct_sdk").setLevel(logging.INFO)
    if os.environ.get("STRUCT_FAIL_SETTINGS_CHECK") == "1":
        from struct_sdk import _auto

        def broken() -> bool:
            raise RuntimeError("settings check failed")

        setattr(_auto, "_django_settings_missing", broken)
    if os.environ.get("STRUCT_DDTRACE_OWNS_DJANGO") == "1":
        from struct_sdk import _auto

        setattr(_auto, "_ddtrace_instrumented", lambda: {"django"})
    if os.environ.get("STRUCT_EXIT_ON_WARNING") == "1":
        import warnings

        setattr(warnings, "showwarning", lambda *args, **kwargs: sys.exit(3))
    if os.environ.get("STRUCT_OWN_STDERR") == "1":
        sys.stderr = _OwnStderr(sys.stderr)
    encoding = os.environ.get("STRUCT_STDERR_ENCODING")
    if encoding:
        file = io.FileIO(os.environ["STRUCT_STDERR_FILE"], "w")
        sys.stderr = io.TextIOWrapper(file, encoding=encoding, line_buffering=True)
        print("app: Struct is starting…", file=sys.stderr)
    if os.environ.get("STRUCT_DEFAULT_SIGNALS") == "1":
        import signal

        signal.signal(signal.SIGPIPE, signal.SIG_DFL)
        signal.signal(signal.SIGXFSZ, signal.SIG_DFL)
    reader = int(os.environ.get("STRUCT_STDERR_READER", "-1"))
    after_check = os.environ.get("STRUCT_AFTER_CHECK")
    if after_check:
        _after_struct_checks_stderr(_fill_stderr if after_check == "fill" else lambda: os.close(reader))
    configure = os.environ.get("STRUCT_CONFIGURE_SETTINGS") == "1"
    if configure:
        from django.conf import settings

        settings.configure(
            DEBUG=DEBUG,
            ALLOWED_HOSTS=ALLOWED_HOSTS,
            ROOT_URLCONF=ROOT_URLCONF,
            SECRET_KEY=CONFIGURED_SECRET_KEY,
            MIDDLEWARE=MIDDLEWARE,
            INSTALLED_APPS=INSTALLED_APPS,
            DATABASES=DATABASES,
            USE_TZ=USE_TZ,
        )
    if os.environ.get("STRUCT_IN_CODE") == "1":
        from struct_sdk import struct

        struct.init(
            "pk-test", service_name="django-app", endpoint=os.environ["STRUCT_ENDPOINT"]
        )
    if reader >= 0 and after_check != "leave":
        os.close(reader)
    if encoding:
        print("app: Struct has started…", file=sys.stderr)
    if not configure:
        os.environ.setdefault("DJANGO_SETTINGS_MODULE", "django_settings_app")
    if len(sys.argv) > 1:
        from django.core.management import execute_from_command_line

        return execute_from_command_line(sys.argv)
    import django
    from django.test import Client

    django.setup()
    response = Client().get("/hello")
    result = {"status": response.status_code, "body": response.content.decode()}
    if downstream := os.environ.get("STRUCT_DOWNSTREAM"):
        import requests

        # At INFO, so that Python doesn't print the record to stderr itself.
        logging.getLogger("shop").setLevel(logging.INFO)
        logging.getLogger("shop").info("calling downstream")
        requests.get(downstream, timeout=10)
    if configure:
        from django.conf import settings

        result["secret_key"] = settings.SECRET_KEY
    print(json.dumps(result))
    if os.environ.get("STRUCT_IN_CODE") == "1":
        from struct_sdk import struct

        struct.shutdown()


if __name__ == "__main__":
    main()
