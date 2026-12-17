"""A Django app for test_django_settings.py that names its settings module itself, as Django's
generated manage.py and wsgi.py do: os.environ.setdefault("DJANGO_SETTINGS_MODULE", ...) runs only
once the app starts, after a zero-code start or an early struct.init() already ran. It serves one
request and prints its status and body as JSON. This module is also the settings module.

STRUCT_IN_CODE=1 calls struct.init() first; STRUCT_LOG=1 prints Struct's log records to stderr;
STRUCT_FAIL_SETTINGS_CHECK=1 makes Struct's settings check raise; STRUCT_DDTRACE_OWNS_DJANGO=1 makes
Struct see a Datadog ddtrace that patched Django."""

import os
import sys

DEBUG = False
ALLOWED_HOSTS = ["*"]
ROOT_URLCONF = "django_settings_app"
SECRET_KEY = "synthetic-test-secret-key-for-a-local-django-app"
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


def main() -> None:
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
    if os.environ.get("STRUCT_IN_CODE") == "1":
        from struct_sdk import struct

        struct.init(
            "pk-test", service_name="django-app", endpoint=os.environ["STRUCT_ENDPOINT"]
        )
    os.environ.setdefault("DJANGO_SETTINGS_MODULE", "django_settings_app")
    import django
    from django.test import Client

    django.setup()
    response = Client().get("/hello")
    print(json.dumps({"status": response.status_code, "body": response.content.decode()}))
    if os.environ.get("STRUCT_IN_CODE") == "1":
        from struct_sdk import struct

        struct.shutdown()


if __name__ == "__main__":
    main()
