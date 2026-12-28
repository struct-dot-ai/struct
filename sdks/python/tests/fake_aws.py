"""A local AWS endpoint for the operations Struct's own services call.

It answers over real HTTP on 127.0.0.1, so botocore's (and aiobotocore's)
serializers, SigV4 signer, retry handler and response parsers all run exactly
as they do against AWS. Only the server side is fake: each protocol family the
application uses has one minimal responder (rest-xml S3, JSON Secrets Manager /
DynamoDB / SQS / CloudWatch Logs, query STS / CloudWatch / SNS, rest-json
Bedrock Runtime and Lambda Invoke).

Faults are scripted per operation: ``fail("GetObject", 500, 500)`` makes the
next two GetObject calls answer 500 before the real response. ``hold`` keeps
the next request for an operation in flight until ``release()``. Every request
is recorded, headers included, so tests can check what reached the wire.

Also imported by ``manual_aws_pipeline.py`` from the server's environment, so
keep it standard-library only.
"""

from __future__ import annotations

import base64
import json
import struct
import threading
import time
import uuid
import zlib
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Optional
from urllib.parse import parse_qs, urlsplit

# Synthetic values only. Tests assert none of them reaches exported telemetry.
ACCESS_KEY_ID = "AKIASTR7008FIXTURE00"
SECRET_ACCESS_KEY = "sample-fixture-secret-access-key-never-exported"
SESSION_TOKEN = "sample-fixture-session-token-never-exported"
SECRET_STRING = '{"api_token": "sample-secret-value-never-exported"}'
OBJECT_BODY = b'{"journal": "sample-object-body-never-exported"}'
PROMPT = "sample-bedrock-prompt"
COMPLETION = "sample-bedrock-completion"
SECRET_ARN = "arn:aws:secretsmanager:us-west-2:000000000000:secret:struct/sample-fixture-AbCdEf"
QUEUE_URL = "https://sqs.us-west-2.amazonaws.com/000000000000/sample-fixture-queue"
SENSITIVE_VALUES = (
    SECRET_ACCESS_KEY,
    SESSION_TOKEN,
    "sample-secret-value-never-exported",
    "sample-object-body-never-exported",
    "sample-message-body-never-exported",
)


_BEDROCK = {
    "converse": "Converse", "converse-stream": "ConverseStream",
    "invoke": "InvokeModel", "invoke-with-response-stream": "InvokeModelWithResponseStream",
}

_METRICS = "amazon-bedrock-invocationMetrics"


def _event_frame(kind: str, payload: dict[str, Any], message_type: str = "event") -> bytes:
    """One event as AWS sends it: lengths, headers, JSON and two checksums."""
    values = {f":{message_type}-type": kind, ":content-type": "application/json", ":message-type": message_type}
    headers = b"".join(bytes([len(k)]) + k.encode() + b"\x07" + struct.pack(">H", len(v)) + v.encode() for k, v in values.items())
    body = json.dumps(payload).encode()
    prelude = struct.pack(">II", 16 + len(headers) + len(body), len(headers))
    message = prelude + struct.pack(">I", zlib.crc32(prelude)) + headers + body
    return message + struct.pack(">I", zlib.crc32(message))


@dataclass
class Request:
    method: str
    path: str
    headers: dict[str, str]
    body: bytes
    operation: str


@dataclass
class _Fault:
    status: int
    code: str


@dataclass
class FakeAws:
    """Start with ``with FakeAws() as aws:``; ``aws.endpoint`` is the URL."""

    delay_seconds: dict[str, float] = field(default_factory=dict)
    # Bedrock's own counts for its answers: input, output, read from the cache and written to it.
    bedrock_tokens: Optional[tuple[int, int, int, int]] = None
    requests: list[Request] = field(default_factory=list)
    _faults: dict[str, list[_Fault]] = field(default_factory=dict)
    _holds: dict[str, threading.Event] = field(default_factory=dict)
    _released: threading.Event = field(default_factory=threading.Event)
    _lock: threading.Lock = field(default_factory=threading.Lock)
    _server: Optional[ThreadingHTTPServer] = None
    _thread: Optional[threading.Thread] = None

    @property
    def endpoint(self) -> str:
        assert self._server is not None
        return f"http://127.0.0.1:{self._server.server_address[1]}"

    def fail(self, operation: str, *statuses: int, code: str = "InternalError") -> None:
        with self._lock:
            self._faults.setdefault(operation, []).extend(_Fault(s, code) for s in statuses)

    def hold(self, operation: str) -> threading.Event:
        """Keep the next ``operation`` request in flight until ``release()``.
        The returned event is set once that request has arrived."""
        arrived = threading.Event()
        with self._lock:
            self._holds[operation] = arrived
        return arrived

    def release(self) -> None:
        self._released.set()

    def operations(self) -> list[str]:
        with self._lock:
            return [r.operation for r in self.requests]

    def __enter__(self) -> "FakeAws":
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length else b""
                fake._answer(self, body)

            do_GET = do_PUT = do_POST = do_HEAD = do_DELETE = _handle

            def log_message(self, *args: Any) -> None:
                pass

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *exc: Any) -> None:
        assert self._server is not None and self._thread is not None
        self.release()
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    # -- request handling -------------------------------------------------

    def _answer(self, handler: BaseHTTPRequestHandler, body: bytes) -> None:
        headers = {k.lower(): v for k, v in handler.headers.items()}
        target = headers.get("x-amz-target", "")
        content_type = headers.get("content-type", "")
        if target:
            operation = target.split(".", 1)[-1]
            responder = self._json
        elif content_type.startswith("application/x-www-form-urlencoded"):
            operation = parse_qs(body.decode())["Action"][0]
            responder = self._query
        elif urlsplit(handler.path).path.startswith("/model/"):
            operation = _BEDROCK[urlsplit(handler.path).path.rpartition("/")[2]]
            responder = self._bedrock
        elif urlsplit(handler.path).path.startswith("/2015-03-31/functions/"):
            operation = "Invoke"
            responder = self._invoke
        else:
            operation = _s3_operation(handler.command, handler.path)
            responder = self._s3
        with self._lock:
            self.requests.append(Request(handler.command, handler.path, headers, body, operation))
            faults = self._faults.get(operation)
            fault = faults.pop(0) if faults else None
            arrived = self._holds.pop(operation, None)
        if arrived is not None:
            arrived.set()
            self._released.wait(timeout=10)
        delay = self.delay_seconds.get(operation)
        if delay:
            time.sleep(delay)
        request_id = str(uuid.uuid4())
        if fault is not None:
            status, reply_headers, payload = self._error(responder, fault, request_id)
        else:
            status, reply_headers, payload = responder(operation, handler, body, request_id)
        handler.send_response(status)
        for key, value in reply_headers.items():
            handler.send_header(key, value)
        handler.send_header("Content-Length", str(len(payload)))
        handler.end_headers()
        if handler.command != "HEAD":
            handler.wfile.write(payload)

    def _error(self, responder: Any, fault: _Fault, request_id: str) -> tuple[int, dict[str, str], bytes]:
        if responder in (self._json, self._bedrock):
            payload = json.dumps({"__type": fault.code, "message": f"fixture {fault.code}"}).encode()
            return fault.status, {"Content-Type": "application/x-amz-json-1.1", "x-amzn-RequestId": request_id}, payload
        if responder == self._query:
            payload = (
                f"<ErrorResponse><Error><Type>Sender</Type><Code>{fault.code}</Code>"
                f"<Message>fixture {fault.code}</Message></Error><RequestId>{request_id}</RequestId></ErrorResponse>"
            ).encode()
            return fault.status, {"Content-Type": "text/xml", "x-amzn-RequestId": request_id}, payload
        payload = (
            f"<Error><Code>{fault.code}</Code><Message>fixture {fault.code}</Message>"
            f"<RequestId>{request_id}</RequestId></Error>"
        ).encode()
        return fault.status, {"Content-Type": "application/xml", "x-amz-request-id": request_id}, payload

    def _s3(self, operation: str, handler: BaseHTTPRequestHandler, body: bytes, request_id: str) -> tuple[int, dict[str, str], bytes]:
        headers = {"x-amz-request-id": request_id, "x-amz-id-2": "fixture-id-2"}
        if operation == "PutObject":
            return 200, {**headers, "ETag": '"fixture-etag"'}, b""
        if operation in ("GetObject", "HeadObject"):
            return 200, {**headers, "ETag": '"fixture-etag"', "Content-Type": "application/json"}, OBJECT_BODY
        if operation == "ListObjectsV2":
            bucket = urlsplit(handler.path).path.strip("/").split("/")[0]
            payload = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
                f"<Name>{bucket}</Name><Prefix>journals/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>"
                "<IsTruncated>false</IsTruncated><Contents><Key>journals/run-1.json</Key>"
                "<LastModified>2026-10-26T00:00:00.000Z</LastModified><ETag>\"fixture-etag\"</ETag>"
                "<Size>51</Size><StorageClass>STANDARD</StorageClass></Contents></ListBucketResult>"
            ).encode()
            return 200, {**headers, "Content-Type": "application/xml"}, payload
        return 200, headers, b""

    def _bedrock(self, operation: str, handler: BaseHTTPRequestHandler, body: bytes, request_id: str) -> tuple[int, dict[str, str], bytes]:
        if self.bedrock_tokens and operation.startswith("InvokeModel"):
            return self._bedrock_model(operation, handler.path, request_id, *self.bedrock_tokens)
        usage = {"inputTokens": 7, "outputTokens": 3, "totalTokens": 10}
        if self.bedrock_tokens:
            kinds = ("inputTokens", "outputTokens", "cacheReadInputTokens", "cacheWriteInputTokens")
            usage = {**dict(zip(kinds, self.bedrock_tokens)), "totalTokens": sum(self.bedrock_tokens)}
        llama = {"generation": COMPLETION, "prompt_token_count": 7, "generation_token_count": 3, "stop_reason": "stop"}
        titan = {"inputTextTokenCount": 7, "results": [{"tokenCount": 3, "outputText": COMPLETION, "completionReason": "FINISH"}]}
        other = {"outputs": [{"text": COMPLETION, "stop_reason": "stop"}]}
        result: dict[str, Any] = {
            "Converse": {
                "output": {"message": {"role": "assistant", "content": [{"text": COMPLETION}]}},
                "stopReason": "end_turn", "usage": usage, "metrics": {"latencyMs": 12},
            },
            "InvokeModel": llama if "llama" in handler.path else titan if "titan" in handler.path else other,
        }
        if operation in result:
            return 200, {"Content-Type": "application/json", "x-amzn-RequestId": request_id}, json.dumps(result[operation]).encode()
        events: dict[str, list[tuple[str, dict[str, Any]]]] = {
            "ConverseStream": [
                ("messageStart", {"role": "assistant"}),
                ("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": COMPLETION}}),
                ("contentBlockStop", {"contentBlockIndex": 0}),
                ("messageStop", {"stopReason": "end_turn"}),
                ("metadata", {"usage": usage, "metrics": {"latencyMs": 12}}),
            ],
            "InvokeModelWithResponseStream": [("chunk", {"bytes": base64.b64encode(json.dumps(
                {**llama, _METRICS: {"inputTokenCount": 7, "outputTokenCount": 3}}).encode()).decode()})],
        }
        payload = b"".join(_event_frame(*event) for event in events[operation])
        return 200, {"Content-Type": "application/vnd.amazon.eventstream", "x-amzn-RequestId": request_id}, payload

    def _bedrock_model(
        self, operation: str, path: str, request_id: str, tokens: int, answered: int, read: int, written: int
    ) -> tuple[int, dict[str, str], bytes]:
        """A model's own format. The counts are where recordings of the real service have them: in the headers, or in
        a stream's last event. Nova's metrics there say 0, next to the right counts. A model with ``failing`` or
        ``damaged`` in its name breaks off its stream, with an error event or with one that isn't whole."""
        cached = {"cacheReadInputTokenCount": read, "cacheWriteInputTokenCount": written}
        if operation == "InvokeModel":
            counts = {"input": tokens, "output": answered, "cache-read-input": read, "cache-write-input": written}
            headers = {f"X-Amzn-Bedrock-{kind}-Token-Count": str(count) for kind, count in counts.items()}
            body: dict[str, Any] = {"outputs": [{"text": COMPLETION, "stop_reason": "stop"}]}
            if "claude" in path:
                body = {"role": "assistant", "content": [{"type": "text", "text": COMPLETION}], "stop_reason": "end_turn",
                        "usage": {"input_tokens": tokens, "output_tokens": answered}}
            return 200, {"Content-Type": "application/json", "x-amzn-RequestId": request_id, **headers}, json.dumps(body).encode()
        metrics = {"inputTokenCount": tokens, "outputTokenCount": answered, **cached}
        usage = {"inputTokens": tokens, "outputTokens": answered, **cached}
        last: dict[str, Any] = {"type": "message_stop", _METRICS: metrics}
        if "nova" in path:
            last = {"metadata": {"usage": usage}, _METRICS: {"inputTokenCount": 0, "outputTokenCount": 0}}
        text, end = (_event_frame("chunk", {"bytes": base64.b64encode(json.dumps(chunk).encode()).decode()}) for chunk in ({"generation": COMPLETION}, last))
        if "failing" in path:
            end = _event_frame("modelStreamErrorException", {"message": "fixture"}, "exception")
        payload = text + (end[:-4] + b"\0\0\0\0" if "damaged" in path else end)
        return 200, {"Content-Type": "application/vnd.amazon.eventstream", "x-amzn-RequestId": request_id}, payload

    def _invoke(self, operation: str, handler: BaseHTTPRequestHandler, body: bytes, request_id: str) -> tuple[int, dict[str, str], bytes]:
        headers = {"Content-Type": "application/json", "x-amzn-RequestId": request_id,
                   "X-Amz-Executed-Version": "$LATEST"}
        return 200, headers, b'{"ok": true}'

    def _json(self, operation: str, handler: BaseHTTPRequestHandler, body: bytes, request_id: str) -> tuple[int, dict[str, str], bytes]:
        result: dict[str, Any] = {}
        if operation == "GetSecretValue":
            result = {"ARN": SECRET_ARN, "Name": "struct/sample-fixture", "SecretString": SECRET_STRING,
                      "VersionId": "fixture-version", "CreatedDate": 1.7e9}
        elif operation == "DescribeTable":
            result = {"Table": {"TableName": json.loads(body)["TableName"], "TableStatus": "ACTIVE", "ItemCount": 0}}
        elif operation == "GetItem":
            result = {"Item": {"pk": {"S": "sample-fixture"}}}
        elif operation == "SendMessage":
            result = {"MessageId": "fixture-message-id", "MD5OfMessageBody": "fixture"}
        elif operation == "GetQueueAttributes":
            result = {"Attributes": {"ApproximateNumberOfMessages": "0"}}
        elif operation == "FilterLogEvents":
            result = {"events": [], "searchedLogStreams": []}
        elif operation == "DescribeLogGroups":
            result = {"logGroups": [{"logGroupName": "/struct/sample"}]}
        headers = {"Content-Type": "application/x-amz-json-1.1", "x-amzn-RequestId": request_id}
        return 200, headers, json.dumps(result).encode()

    def _query(self, operation: str, handler: BaseHTTPRequestHandler, body: bytes, request_id: str) -> tuple[int, dict[str, str], bytes]:
        namespace = {
            "AssumeRole": "https://sts.amazonaws.com/doc/2011-06-15/",
            "GetCallerIdentity": "https://sts.amazonaws.com/doc/2011-06-15/",
            "DescribeAlarms": "http://monitoring.amazonaws.com/doc/2010-08-01/",
            "ListTopics": "http://sns.amazonaws.com/doc/2010-03-31/",
            "Publish": "http://sns.amazonaws.com/doc/2010-03-31/",
            "PublishBatch": "http://sns.amazonaws.com/doc/2010-03-31/",
        }.get(operation, "https://sts.amazonaws.com/doc/2011-06-15/")
        inner = {
            "AssumeRole": (
                "<Credentials><AccessKeyId>ASIASTR7008ASSUMED00</AccessKeyId>"
                "<SecretAccessKey>sample-fixture-secret-access-key-never-exported</SecretAccessKey>"
                "<SessionToken>sample-fixture-session-token-never-exported</SessionToken>"
                "<Expiration>2099-01-01T00:00:00Z</Expiration></Credentials>"
                "<AssumedRoleUser><AssumedRoleId>AROA:struct</AssumedRoleId>"
                "<Arn>arn:aws:sts::000000000000:assumed-role/struct/struct</Arn></AssumedRoleUser>"
            ),
            "GetCallerIdentity": (
                "<UserId>AIDASTR7008</UserId><Account>000000000000</Account>"
                "<Arn>arn:aws:iam::000000000000:user/sample</Arn>"
            ),
            "DescribeAlarms": "<MetricAlarms/>",
            "ListTopics": "<Topics/>",
            "Publish": "<MessageId>fixture-message-id</MessageId>",
            "PublishBatch": "<Successful/><Failed/>",
        }.get(operation, "")
        payload = (
            f'<{operation}Response xmlns="{namespace}"><{operation}Result>{inner}</{operation}Result>'
            f"<ResponseMetadata><RequestId>{request_id}</RequestId></ResponseMetadata></{operation}Response>"
        ).encode()
        return 200, {"Content-Type": "text/xml", "x-amzn-RequestId": request_id}, payload


def _s3_operation(method: str, path: str) -> str:
    parts = urlsplit(path)
    has_key = "/" in parts.path.strip("/")
    if method == "PUT" and has_key:
        return "PutObject"
    if method == "GET" and has_key:
        return "GetObject"
    if method == "HEAD" and has_key:
        return "HeadObject"
    if method == "GET" and "list-type=2" in parts.query:
        return "ListObjectsV2"
    return f"S3{method}"
