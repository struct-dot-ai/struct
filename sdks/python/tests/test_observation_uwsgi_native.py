"""A real SDK under a stand-in uWSGI: public init reaches the startup check, and
`ObservationHealth` keeps its conditions. Needs the native capture module (CPython 3.12)."""

from __future__ import annotations

import logging

from .test_observation_compact_events import start as start
from .test_observation_uwsgi import MASTER, SELF, _install


def test_a_real_sdk_under_uwsgi_reports_the_conditions_through_its_health(
    start, monkeypatch, caplog
):
    """Public init reaches the check, and `ObservationHealth` keeps both conditions."""
    _install(monkeypatch, MASTER, has_threads=0, master=SELF, numproc=4)
    with caplog.at_level(logging.WARNING, logger="struct_sdk"):
        session = start(collect=False)
    entries = session.owner.health._entries
    assert {
        key: (entry.condition.reason, entry.condition.code)
        for key, entry in entries.items()
        if key.startswith("uwsgi:")
    } == {
        "uwsgi:threads": ("incompatible", "uwsgi_threads_disabled"),
        "uwsgi:fork": ("incompatible", "uwsgi_fork_unrepaired"),
    }
    assert (
        sum(
            "capture no Observations" in record.getMessage()
            for record in caplog.records
        )
        == 1
    )
