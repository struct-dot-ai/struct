"""The uWSGI startup check: which settings a uWSGI process lacks for workers to capture.

The ``uwsgi`` module exists only inside uWSGI, so these tests install a stand-in with the
attributes uWSGI 2.0.31's Python plugin publishes (``opt`` with bytes values and ``True`` flags,
``has_threads``, ``masterpid()``, ``numproc``, ``worker_id()``, ``mule_id()``). The live run
under real uWSGI is in the PR description.
"""

from __future__ import annotations

import logging
import os
import sys
import types

import pytest

from struct_sdk._observations import runtime, uwsgi

BOTH = (uwsgi.THREADS, uwsgi.FORK_REPAIR)


SELF = "this process"


def _install(
    monkeypatch, opt, *, has_threads=1, master=None, numproc=None, worker=0, mule=None
):
    """``master``/``numproc`` left None leave ``masterpid()``/``numproc`` out, as in an older
    uwsgi module; ``master=SELF`` makes this process the master."""
    module = types.ModuleType("uwsgi")
    module.opt = opt
    if has_threads is not None:
        module.has_threads = has_threads
    if master is not None:
        pid = os.getpid() if master == SELF else master
        module.masterpid = lambda: pid
    if numproc is not None:
        module.numproc = numproc
    if worker is not None:
        module.worker_id = lambda: worker
    if mule is not None:
        module.mule_id = lambda: mule
    monkeypatch.setitem(sys.modules, "uwsgi", module)


def test_outside_uwsgi_nothing_is_missing(monkeypatch):
    monkeypatch.delitem(sys.modules, "uwsgi", raising=False)
    assert uwsgi.missing_settings() == ()


MASTER = {"master": True, "processes": b"4"}
FORK = (uwsgi.FORK_REPAIR,)
FIRST = (uwsgi.FORK_REPAIR_NO_MASTER,)


@pytest.mark.parametrize(
    ("opt", "has_threads", "master", "numproc", "worker", "missing"),
    [
        # uWSGI's defaults with a master: threads were off before recent releases.
        (MASTER, 0, SELF, 4, 0, BOTH),
        (MASTER, 1, SELF, 4, 0, FORK),
        # Each supported setup with init() in the master.
        ({**MASTER, "py-call-uwsgi-fork-hooks": True}, 1, SELF, 4, 0, ()),
        ({**MASTER, "py-call-osafterfork": True}, 1, SELF, 4, 0, ()),
        # init() in the master with lazy-apps or lazy (a module the master loads called it): the
        # workers still inherit it, so neither is a fix there.
        ({**MASTER, "lazy-apps": True}, 1, SELF, 4, 0, FORK),
        ({**MASTER, "lazy": True}, 1, SELF, 4, 0, FORK),
        # A repair setting turned off in an ini file is not a repair.
        ({**MASTER, "py-call-osafterfork": b"false"}, 1, SELF, 4, 0, FORK),
        # An option that turns the master on without `master` (here `touch-reload`).
        ({"touch-reload": b"app.py"}, 1, SELF, 1, 0, FORK),
        # No master: one process runs its only worker itself; more are forked from the first.
        ({"processes": b"1"}, 1, 0, 1, 0, ()),
        ({"processes": b"3"}, 1, 0, 3, 0, FIRST),
        # Without a master, only the fork hooks repair: py-call-osafterfork also runs in the
        # first process, never forked, and crashes it.
        ({"processes": b"3", "py-call-uwsgi-fork-hooks": True}, 1, 0, 3, 0, ()),
        ({"processes": b"3", "py-call-osafterfork": True}, 1, 0, 3, 0, FIRST),
        # No master, lazy-apps: init() runs in worker 1, after its ID is set.
        ({"processes": b"3", "lazy-apps": True}, 1, 0, 3, 1, ()),
        # init() in a worker (lazy-apps) inherits nothing; only threads matter there.
        (MASTER, 0, 1234, 4, 2, (uwsgi.THREADS,)),
        (MASTER, 1, 1234, 4, 2, ()),
        # A mule's init() inherits nothing either.
        (MASTER, 1, 1234, 4, 0, ()),
    ],
)
def test_the_settings_a_uwsgi_process_lacks(
    monkeypatch, opt, has_threads, master, numproc, worker, missing
):
    _install(
        monkeypatch,
        opt,
        has_threads=has_threads,
        master=master,
        numproc=numproc,
        worker=worker,
    )
    assert uwsgi.missing_settings() == missing


@pytest.mark.parametrize(
    ("opt", "worker", "mule", "missing"),
    [
        (MASTER, 0, None, FORK),
        (MASTER, 2, None, ()),
        (MASTER, 0, 1, ()),
        ({"workers": b"2"}, 0, None, FIRST),
        ({"processes": b"1"}, 0, None, ()),
    ],
)
def test_without_masterpid_the_options_decide_who_forks(
    monkeypatch, opt, worker, mule, missing
):
    _install(monkeypatch, opt, worker=worker, mule=mule)
    assert uwsgi.missing_settings() == missing


@pytest.mark.parametrize(
    ("opt", "threads_on"),
    [
        ({}, False),
        ({"enable-threads": True}, True),
        ({"enable-threads": b"0"}, False),
        ({"threads": b"2"}, True),
        ({"threads": b"1"}, False),
        ({"threads": [b"4", b"1"]}, False),  # repeated: the last one wins
    ],
)
def test_without_has_threads_the_options_decide(monkeypatch, opt, threads_on):
    _install(
        monkeypatch, {"processes": b"1", **opt}, has_threads=None, master=0, numproc=1
    )
    assert (uwsgi.THREADS not in uwsgi.missing_settings()) is threads_on


class _Health:
    def __init__(self):
        self.reports = []

    def report(self, key, **fields):
        self.reports.append((key, fields["code"], fields["reason"]))


def test_the_master_reports_each_missing_setting_and_warns_once(monkeypatch, caplog):
    _install(monkeypatch, MASTER, has_threads=0, master=SELF, numproc=4)
    health = _Health()
    with caplog.at_level(logging.WARNING, logger="struct_sdk"):
        runtime._check_uwsgi(health)
    assert health.reports == [
        ("uwsgi:threads", "uwsgi_threads_disabled", "incompatible"),
        ("uwsgi:fork", "uwsgi_fork_unrepaired", "incompatible"),
    ]
    assert [record.getMessage() for record in caplog.records] == [
        "Struct: uWSGI workers capture no Observations: they need threads on (enable-threads) "
        "and either py-call-uwsgi-fork-hooks or py-call-osafterfork, or init() called in each "
        "worker instead of before the fork"
    ]


def test_a_supported_setup_reports_nothing(monkeypatch, caplog):
    _install(
        monkeypatch, {**MASTER, "py-call-osafterfork": True}, master=SELF, numproc=4
    )
    health = _Health()
    with caplog.at_level(logging.WARNING, logger="struct_sdk"):
        runtime._check_uwsgi(health)
    assert health.reports == [] and caplog.records == []
