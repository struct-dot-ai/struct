# Struct Python SDK

Collect logs, metrics, and traces from Python services with OpenTelemetry. Once
the SDK is running, use Struct Observations to add telemetry without editing
application code or redeploying.

## Set up a service

```bash
pip install "struct-sdk[auto]"
```

Create an ingest key and store it as `STRUCT_INGEST_KEY` in your service's
environment. Initialize the SDK once at process startup, before importing
instrumented libraries.

```python
import os
from struct_sdk import struct

struct.init(
    ingest_key=os.environ["STRUCT_INGEST_KEY"],
    service_name="checkout-api",
    environment="production",
)
```

For Django, set `DJANGO_SETTINGS_MODULE` in the process environment before the
app starts, or call `django.conf.settings.configure()` before `struct.init()`.
Django's generated `manage.py` and `wsgi.py` set the variable only after an
`init()` placed above that line has run. Without settings at `init()`, Struct
leaves Django untraced so the app keeps its own settings, and shows one
`UserWarning` per process. Setting the variable later does not turn Django
tracing on; restart the process with it set. `manage.py runserver` with
auto-reload is the exception: it is traced without the variable and shows no
warning, because the process that answers requests gets the variable from the
one that started it. `runserver --noreload` and production servers such as
Gunicorn and Uvicorn still need it set before the app starts.

The SDK supports Python 3.10 and later. [Python setup guide](https://docs.struct.ai/observability/instrumentation/python)

## Supported libraries

The `auto` extra provides OpenTelemetry instrumentation for installed libraries.

| Area | Libraries |
| --- | --- |
| Web frameworks | Django (with settings at startup, see above), Falcon, FastAPI, Flask, Pyramid, Starlette, Tornado, aiohttp |
| HTTP and RPC | Requests, HTTPX, aiohttp, urllib, urllib3, gRPC |
| Databases and caches | psycopg, psycopg2, aiopg, asyncpg, MySQL Connector/Python, PyMySQL, mysqlclient, pymssql, sqlite3, PyMongo, Cassandra, Redis, pymemcache, Tortoise ORM |
| Messaging and jobs | Celery, pika, aio-pika, aiokafka, confluent-kafka, kafka-python |
| Cloud and runtime | Boto3/botocore, aiobotocore, Python logging and threading, Jinja2 |

SQLAlchemy tracing is opt-in. Additional integrations include structlog, the
Azure SDK, Google Cloud gRPC clients, and Temporal.

Supported AI integrations include Anthropic, OpenAI, Google GenAI, LiteLLM,
Pydantic AI, LangChain, LangGraph, LlamaIndex, CrewAI, AutoGen, AG2, MCP clients,
the OpenAI Agents SDK, and the Claude Agent SDK.

## Add telemetry to a running service

Publish an Observation through the Struct CLI or ask your coding agent to set
one up. An Observation tells the running SDK where to capture events, spans,
or metrics. Live capture requires a supported native runtime on CPython 3.12,
3.13, or 3.14 (3.14.5 or later; free-threaded builds aren't supported) and a key
with access to Observation configuration. [Observations guide](https://docs.struct.ai/observability/observations/overview)
