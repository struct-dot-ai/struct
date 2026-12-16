"""Collectors for GenAI contracts, separate from Observation health assertions."""

from opentelemetry.sdk._logs import ReadableLogRecord
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter


class GenAILogExporter(InMemoryLogRecordExporter):
    def get_finished_logs(self) -> tuple[ReadableLogRecord, ...]:
        # Public init also produces structured capability/configuration health. Keep
        # every other record so unexpected GenAI/app output still fails exact counts.
        # Health's identity, fan-out and delivery are asserted by its dedicated suites.
        return tuple(
            item for item in super().get_finished_logs()
            if not str(item.log_record.event_name or "").startswith("struct.observations.health")
        )
