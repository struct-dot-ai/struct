"""Plain Anthropic SDK mocks used by tests that exercise the SDK's
Anthropic integration without hitting the network."""

from __future__ import annotations

from typing import Any


class MockAnthropicResponse:
    """Minimal stand-in for Anthropic's ``Message`` type."""

    def __init__(
        self,
        usage: Any = None,
        model: str = "claude-3-5-sonnet-20241022",
        stop_reason: str = "end_turn",
        id: str = "msg_test_123",
        content: Any = None,
    ) -> None:
        self.usage = usage if usage is not None else _MockUsage()
        self.model = model
        self.stop_reason = stop_reason
        self.id = id
        self.content = content if content is not None else []


class _MockUsage:
    def __init__(self, input_tokens: int = 10, output_tokens: int = 20) -> None:
        self.input_tokens = input_tokens
        self.output_tokens = output_tokens


class MockAnthropicMessages:
    """Stand-in for ``client.messages`` — ``create()`` returns a configured response."""

    def __init__(
        self,
        response: Any = None,
        raises: Exception | None = None,
    ) -> None:
        self._response = response if response is not None else MockAnthropicResponse()
        self._raises = raises
        self.create_calls: list[dict[str, Any]] = []

    def create(self, **kwargs: Any) -> Any:
        self.create_calls.append(kwargs)
        if self._raises is not None:
            raise self._raises
        return self._response


class MockAnthropicClient:
    """Minimal stand-in for ``anthropic.Anthropic``."""

    def __init__(
        self,
        response: Any = None,
        raises: Exception | None = None,
    ) -> None:
        self.messages = MockAnthropicMessages(response=response, raises=raises)
