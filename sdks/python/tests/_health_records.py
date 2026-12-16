"""Health records the reporter sends, for tests: a recording stand-in for the native queue's
``offer_health`` and the records as the consumer rebuilds them. Imports nothing beyond the
standard library, so native test files can use it in an environment without the SDK's optional
instrumentation packages."""

import types


class RecordingSink:
    """Stands in for the native owner's ``offer_health``: keeps each call's records."""

    def __init__(self):
        self.calls = []
        self.answer = None

    def __call__(self, conditions, ids):
        self.calls.append((list(conditions), list(ids)))
        return (len(conditions) + len(ids), 0) if self.answer is None else self.answer


def record_health(owner):
    """Every health record the reporter sends from now on, whichever path takes it (the native
    queue, or the OTel logs path when that sends no compact batches), for `records`."""
    recorder = RecordingSink()
    native = owner.health._sink

    def sink(conditions, ids):
        recorder(conditions, ids)
        return native(conditions, ids) if native is not None else None

    owner.health.attach(sink)
    return recorder


_FIELDS = ("observation_id", "condition_key", "reason", "code", "process_sequence", "overflow_count")


def records(sink):
    """Each condition record sent, as its rebuilt attributes, with its representative IDs."""
    sent = []
    for conditions, ids in sink.calls:
        for values in conditions:
            assert len(values) == len(_FIELDS)  # Nothing else travels: the six fields alone.
            attributes = {"struct.observations." + name: value for name, value in zip(_FIELDS, values)}
            key, sequence = values[1], values[4]
            sent.append(types.SimpleNamespace(
                attributes=attributes,
                ids=[identifier for owner, at, identifier in ids if (owner, at) == (key, sequence)],
            ))
    return sent
