"""A real mid-stream client disconnect for ASGI apps.

``httpx.ASGITransport`` awaits the whole application and buffers the response
body before returning it, so a test that stops reading early never disconnects
anything: the endpoint has already finished. This drives the app the way a
server does when its client goes away: after N body chunks, ``receive``
reports ``http.disconnect`` while the app is still streaming, and Starlette's
``StreamingResponse`` cancels the stream.
"""

from __future__ import annotations

import asyncio
from typing import Any


async def stream_until_disconnect(
    app: Any,
    path: str,
    chunks_before_disconnect: int,
    *,
    method: str = "GET",
    body: bytes = b"",
    timeout: float = 10.0,
) -> int:
    """Serve one request to ``app`` and disconnect after ``chunks_before_disconnect``
    non-empty body chunks. Returns the number of non-empty body chunks sent."""
    disconnected = asyncio.Event()
    request_delivered = False
    body_chunks = 0

    async def receive() -> dict[str, Any]:
        nonlocal request_delivered
        if not request_delivered:
            request_delivered = True
            return {"type": "http.request", "body": body, "more_body": False}
        await disconnected.wait()
        return {"type": "http.disconnect"}

    async def send(message: dict[str, Any]) -> None:
        nonlocal body_chunks
        if message["type"] == "http.response.body" and message.get("body"):
            body_chunks += 1
            if body_chunks >= chunks_before_disconnect:
                disconnected.set()

    headers = [(b"host", b"test")]
    if body:
        headers.append((b"content-type", b"application/json"))
    scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": method,
        "scheme": "http",
        "path": path,
        "raw_path": path.encode(),
        "root_path": "",
        "query_string": b"",
        "headers": headers,
        "client": ("127.0.0.1", 50000),
        "server": ("test", 80),
    }
    await asyncio.wait_for(app(scope, receive, send), timeout=timeout)
    return body_chunks
