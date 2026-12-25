"""Struct's last send in the processes that end without running ``atexit``.

- Uvicorn 0.29 and later. When a signal stops the server, it shuts the app down, then raises the
  same signal again. For SIGTERM that ends the process on the spot.
- A worker that ``multiprocessing`` forked, before Python 3.13. It leaves through ``os._exit``.

Each sends what Struct holds and leaves it on. The process may still go on, with a signal handler
of the app's own for example, and ``atexit`` then shuts Struct down as in any other process.
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import signal
import sys
import time
from typing import Any, Callable

from struct_sdk.core import _contain_logged, _sdk_instances, _suppressed


def register() -> None:
    import wrapt

    # At once under ``uvicorn main:app``, which imports the module before the app.
    wrapt.register_post_import_hook(_on_uvicorn, "uvicorn.server")
    process = sys.modules.get("multiprocessing.process")
    if sys.version_info < (3, 13) and process is not None and process.parent_process() is not None:
        from multiprocessing import util

        util.Finalize(None, _contain_logged, (_flush,), {"site": "multiprocessing.flush"}, exitpriority=0)


def _start_flush() -> Callable[[], bool]:
    """``StructSDK._start_flush`` for every SDK: whether any is still worth waiting for."""
    sending = [sdk._start_flush() for sdk in list(_sdk_instances.values())]
    return lambda: any(unfinished() for unfinished in sending)


def _flush() -> None:
    unfinished = _start_flush()
    while unfinished():
        time.sleep(0.01)


def _on_uvicorn(module: Any) -> None:
    _contain_logged(lambda: _flush_after_shutdown(module.Server), site="uvicorn.patch")


def _flush_after_shutdown(server: Any) -> None:
    """``Server.shutdown`` and ``_captured_signals``, the signals Uvicorn will raise again, are
    Uvicorn's own. Without either, the server runs and stops as it does without Struct."""
    original = server.shutdown
    if getattr(original, "__struct_wrapped__", False) or not inspect.iscoroutinefunction(original):
        return

    @functools.wraps(original)
    async def shutdown(self: Any, *args: Any, **kwargs: Any) -> Any:
        try:
            return await original(self, *args, **kwargs)
        finally:
            try:
                # Not after Ctrl-C alone: that raises KeyboardInterrupt, and ``atexit`` runs.
                if set(self._captured_signals) - {signal.SIGINT}:
                    unfinished = _start_flush()
                    while unfinished():
                        await asyncio.sleep(0.01)  # The loop may serve more than this server.
            except Exception:
                _suppressed("uvicorn.flush")

    shutdown.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    server.shutdown = shutdown
