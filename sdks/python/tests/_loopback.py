"""A loopback HTTP endpoint for the launcher tests: Struct's ingest, a fake Datadog Agent or a
downstream service."""

from __future__ import annotations

import gzip
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any


class LoopbackServer:
    """Answers 200 with JSON (an empty sampling-rate map on the Agent's `/v0.*` routes, `answer`
    elsewhere) and, if asked, records each request's path and lower-cased headers in `requests`,
    and its path and body, gzip-decoded, in `bodies`."""

    def __init__(self, record: bool = True, answer: bytes = b"{}") -> None:
        self.requests: list[tuple[str, dict[str, str]]] = []
        self.bodies: list[tuple[str, bytes]] = []
        server = self

        class Handler(BaseHTTPRequestHandler):
            def _answer(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                if record:
                    if self.headers.get("Content-Encoding") == "gzip":
                        body = gzip.decompress(body)
                    server.requests.append((self.path, {k.lower(): v for k, v in self.headers.items()}))
                    server.bodies.append((self.path, body))
                reply = b'{"rate_by_service":{}}' if self.path.startswith("/v0.") else answer
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

            do_GET = do_POST = do_PUT = _answer

            def log_message(self, *args: Any) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.http.server_address[1]}"

    def clear(self) -> None:
        self.requests.clear()
        self.bodies.clear()

    def close(self) -> None:
        self.http.shutdown()
        self.http.server_close()
