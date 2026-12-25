"""A stdio MCP server for ``test_mcp.py``'s network-transport tests. One tool
returns the request's ``params._meta`` and JSON-RPC id as JSON; the other never
answers."""

from __future__ import annotations

import json
from importlib.metadata import version
from typing import Any

import anyio

if int(version("mcp").split(".", 1)[0]) >= 2:
    from mcp.server import MCPServer as _Server
    from mcp.server.mcpserver import Context
else:
    from mcp.server.fastmcp import Context, FastMCP as _Server

server = _Server("echo")


@server.tool()
def echo_meta(ctx: Context, city: str = "") -> str:
    """Return the request's _meta and id, whatever the city."""
    meta: Any = ctx.request_context.meta
    if meta is not None and not isinstance(meta, dict):
        meta = meta.model_dump()
    return json.dumps({"meta": meta, "request_id": str(ctx.request_context.request_id)})


@server.tool()
async def wait(ctx: Context) -> None:
    """Report the request's id as progress, then wait forever."""
    await ctx.report_progress(0, message=str(ctx.request_context.request_id))
    await anyio.sleep_forever()


if __name__ == "__main__":
    server.run("stdio")
