"""A framework's model call that ends the way LangChain ends its async calls."""

from __future__ import annotations

import asyncio

from struct_sdk.core import reset_genai, suppress_genai_token


async def framework_call_ends_on_another_task() -> None:
    """Own a model call on this task and end it on another. This task keeps the
    context the call was made in, so only the call's own end can release it."""
    call = suppress_genai_token()

    async def end() -> None:
        reset_genai(call)

    await asyncio.create_task(end())
