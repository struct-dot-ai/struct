"""Resolve verified artifacts for temporary Observation event layout documents.

For paired and multi-output point definitions, this module resolves artifact actions and the
selected target's ``code.*`` facts for the event layouts. The native installer prepares spans,
span updates and metrics directly from definition records. The helper runs during installation
and leaves the registered outputs with the native owner.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Mapping, NamedTuple

BindingKey = tuple[int, str, str]


class CodeTarget(NamedTuple):
    """A selected target's plain values for preparing an event layout."""

    qualname: str
    filename: str | None
    first_line: int | None


@dataclass(frozen=True)
class _Action:
    output_id: str
    kind: str
    spec: dict[str, Any]
    prefix: str


@dataclass(frozen=True)
class OutputBinding:
    key: BindingKey
    definition_id: str
    code: dict[str, Any]
    actions: dict[str, _Action]

    @property
    def has_events(self) -> bool:
        """Whether any of its outputs is an event."""
        return any(action.kind == "event" for action in self.actions.values())


def output_binding(artifact: Mapping[str, Any], target: CodeTarget, key: BindingKey) -> OutputBinding:
    """Bind a verified artifact to Discovery's selected target facts; no app inspection. Action
    pointers and ``code.*`` are resolved here, never at capture. Raises on an artifact that isn't
    the shape the server verified."""
    code: dict[str, Any] = {
        "code.function.name": artifact["definition"]["target"]["module"] + "." + target.qualname
    }
    if target.filename is not None:
        code["code.file.path"] = target.filename
    if target.first_line is not None:
        code["code.line.number"] = target.first_line
    definition = artifact["definition"]
    actions = {}
    for output in artifact["outputs"]:
        path = output["action_path"]
        node = definition
        for part in path.strip("/").split("/"):
            node = node[int(part)] if isinstance(node, list) else node[part]
        kind = "metric" if "/metrics/" in path else path.rsplit("/", 1)[1]
        prefix = path.split("/emit/")[0]
        prefix = prefix + "/capture/" if prefix else ""
        actions[path] = _Action(output["output_id"], kind, node, prefix)
    return OutputBinding(key, artifact["definition_id"], code, actions)
