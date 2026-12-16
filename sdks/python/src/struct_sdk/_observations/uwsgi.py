"""The uWSGI settings Observations need, read at ``init()``.

By default uWSGI's master imports the application and forks workers from C, without CPython's
after-fork repair, so a worker inherits an initialised SDK it may not use: it refuses every
capture and counts ``fork_unrepaired``, which it can never report. And with threads off (the
default before recent uWSGI releases), uWSGI does not let the SDK's own threads run while a
worker waits in its C loop, so configuration and delivery stall. Supported setups enable
threads and either start the SDK in each worker (``lazy-apps``, so ``init()`` never runs in the
master) or have uWSGI run CPython's repair in each worker (``py-call-uwsgi-fork-hooks`` or,
with a master, ``py-call-osafterfork``). So when ``init()`` runs in the process that forks the
workers, only those help: ``lazy-apps`` there means something the master loads (``shared-import``,
say) initialised the SDK anyway. A repaired worker re-arms on its own thread and captures. The master
reports what is missing with a warning and health conditions; with threads off the master can't
run the thread that delivers health either, so there the warning is what is seen.
"""

from __future__ import annotations

import importlib
import os
from collections.abc import Mapping
from typing import Any

THREADS = "threads on (enable-threads)"
FORK_REPAIR = (
    "either py-call-uwsgi-fork-hooks or py-call-osafterfork, "
    "or init() called in each worker instead of before the fork"
)
# Without a master, uWSGI runs CPython's repair (`py-call-osafterfork`) in the first process too,
# which was never forked: CPython drops every other thread there, and the SDK's threads crash it.
FORK_REPAIR_NO_MASTER = "either py-call-uwsgi-fork-hooks, or init() called in each worker instead of before the fork"
_OFF = frozenset({"0", "false", "off", "no"})


def missing_settings() -> tuple[str, ...]:
    """What this uWSGI process lacks for workers to capture, in the order to fix it; empty
    outside uWSGI."""
    try:
        # Exists only inside a uWSGI process, built into its Python plugin.
        uwsgi = importlib.import_module("uwsgi")
    except ImportError:
        return ()
    opt = getattr(uwsgi, "opt", None)
    if not isinstance(opt, Mapping):
        return ()
    missing = []
    if not _threads_on(uwsgi, opt):
        missing.append(THREADS)
    forks = _forks_with_this_process(uwsgi, opt)
    if forks == "master" and not (
        _on(opt.get("py-call-uwsgi-fork-hooks")) or _on(opt.get("py-call-osafterfork"))
    ):
        missing.append(FORK_REPAIR)
    elif forks == "first" and not _on(opt.get("py-call-uwsgi-fork-hooks")):
        missing.append(FORK_REPAIR_NO_MASTER)
    return tuple(missing)


def _threads_on(uwsgi: Any, opt: Mapping[str, Any]) -> bool:
    """Whether uWSGI lets the application's threads run.

    The plugin publishes its own answer as ``has_threads``. Recent releases (2.0.31 checked) turn
    threads on by default and call ``--enable-threads`` a stub; older ones need it, or
    ``--threads`` above 1, and their options are read when the answer is missing.
    """
    try:
        return int(uwsgi.has_threads) > 0
    except Exception:
        return _on(opt.get("enable-threads")) or _number(opt.get("threads")) > 1


def _forks_with_this_process(uwsgi: Any, opt: Mapping[str, Any]) -> str | None:
    """Whether workers will be forked from this process, inheriting what it initialises:
    ``"master"`` if it is uWSGI's master, ``"first"`` if it is the first process of a server with
    no master, else None.

    uWSGI answers this itself: ``masterpid()`` is the master's process ID (0 without one), and
    the master forks every worker. Many options turn the master on without ``master`` being set
    (``stats``, ``touch-reload``, ``cron``, ...), so the options alone can't tell. ``init()`` in
    a worker (under ``lazy-apps``), a mule or a spooler inherits nothing. Without a master, the
    first process runs worker 1 itself and forks the others.
    """
    try:
        master = int(uwsgi.masterpid())
        processes = int(uwsgi.numproc)
    except Exception:
        return _forks_by_options(uwsgi, opt)
    if master > 0:
        return "master" if master == os.getpid() else None
    return "first" if processes > 1 and _id(uwsgi, "worker_id") == 0 else None


def _forks_by_options(uwsgi: Any, opt: Mapping[str, Any]) -> str | None:
    """For a uwsgi module without ``masterpid`` or ``numproc``: read the options."""
    if _id(uwsgi, "worker_id") > 0 or _id(uwsgi, "mule_id") > 0:
        return None
    if _on(opt.get("master")):
        return "master"
    processes = _number(opt.get("processes")) or _number(opt.get("workers")) or 1
    return "first" if processes > 1 else None


def _id(uwsgi: Any, name: str) -> int:
    try:
        return int(getattr(uwsgi, name)())
    except Exception:
        return 0


def _value(raw: Any) -> Any:
    # A repeated option is a list; the last one wins, as in uWSGI.
    if isinstance(raw, list):
        raw = raw[-1] if raw else None
    if isinstance(raw, bytes):
        raw = raw.decode("latin-1")
    return raw


def _on(raw: Any) -> bool:
    value = _value(raw)
    if value is None or value is False:
        return False
    if value is True:
        return True
    return str(value).strip().lower() not in _OFF


def _number(raw: Any) -> int:
    value = _value(raw)
    if value is None or isinstance(value, bool):
        return 0
    try:
        return int(str(value).strip())
    except ValueError:
        return 0
