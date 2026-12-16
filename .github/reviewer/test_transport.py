"""Check the reviewer wire format with synthetic responses only."""

import io
import json
import os
import unittest
from unittest.mock import patch

import run
import transport


class ResponseTests(unittest.TestCase):
    def setUp(self):
        env = patch.dict(
            os.environ,
            AZURE_RESOURCE="example",
            AZURE_OPENAI_KEY="test",
            AZURE_DEPLOYMENT="review",
        )
        env.start()
        self.addCleanup(env.stop)
        self.message = {
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": '{"summary":"checked"}'}],
        }

    def test_structured_request_and_reasoning(self):
        packet = {"title": "Sample change"}
        with patch("transport.request") as send:
            send.return_value = {
                "status": "completed",
                "output": [{"type": "reasoning"}, self.message],
            }
            self.assertEqual(transport.review_model(packet), {"summary": "checked"})
            send.assert_called_once()
            host, path, headers, body = send.call_args.args
            self.assertEqual(host, "example.openai.azure.com")
            self.assertEqual(path, "/openai/v1/responses")
            self.assertEqual(headers, {"api-key": "test"})
            self.assertEqual(body["model"], "review")
            self.assertIs(body["store"], False)
            self.assertNotIn("tools", body)
            self.assertTrue(body["instructions"])
            self.assertEqual(json.loads(body["input"]), packet)
            fmt = body["text"]["format"]
            self.assertEqual(fmt["type"], "json_schema")
            self.assertIs(fmt["strict"], True)
            self.check_schema(fmt["schema"])
            decision = fmt["schema"]["$defs"]["decision"]
            self.assertEqual(set(decision["properties"]), set(decision["required"]))
            self.assertIn("path", decision["required"])
            self.assertIn("line", decision["required"])

    def check_schema(self, schema):
        if isinstance(schema, dict):
            self.assertFalse(set(schema).intersection({
                "maxLength", "minLength", "pattern", "minimum", "maximum",
                "maxItems", "minItems",
            }))
            if schema.get("type") == "object":
                self.assertIs(schema["additionalProperties"], False)
                self.assertEqual(set(schema["properties"]), set(schema["required"]))
            for child in schema.values():
                self.check_schema(child)
        elif isinstance(schema, list):
            for child in schema:
                self.check_schema(child)

    def test_reject_incomplete_refused_or_ambiguous_output(self):
        for output in (
            [],
            [{"type": "reasoning"}],
            [self.message, self.message],
            [{"type": "function_call"}, self.message],
            [dict(self.message, role="user")],
            [dict(self.message, status="incomplete")],
            [dict(self.message, content=[{"type": "refusal"}])],
            [dict(self.message, content=self.message["content"] * 2)],
            [dict(self.message, content=[{"type": "output_text", "text": "[]"}])],
            [dict(self.message, content=[{"type": "output_text", "text": "{"}])],
        ):
            with self.subTest(output=output), patch("transport.request") as send:
                send.return_value = {"status": "completed", "output": output}
                with self.assertRaises(ValueError):
                    transport.review_model({})
                send.assert_called_once()

    def test_incomplete_response_is_never_used(self):
        with patch("transport.request") as send:
            send.return_value = {"status": "incomplete", "output": [self.message]}
            with self.assertRaises(RuntimeError):
                transport.review_model({})
            send.assert_called_once()

    def test_http_failure_keeps_only_status(self):
        with patch("transport.http.client.HTTPSConnection") as connect:
            response = connect.return_value.getresponse.return_value
            response.status = 400
            with self.assertRaises(transport.HTTPFailure) as failure:
                transport.request("example.invalid", "/example", {})
            self.assertEqual(str(failure.exception), "HTTP 400")
            response.read.assert_not_called()
            connect.return_value.close.assert_called_once()

    def test_reject_error_or_missing_output(self):
        with patch("transport.request") as send:
            send.return_value = {"status": "completed"}
            with self.assertRaises(ValueError):
                transport.review_model({})
            send.return_value.update(output=[self.message], error={"code": "example"})
            with self.assertRaises(RuntimeError):
                transport.review_model({})

    def test_size_limit_includes_trailing_bytes(self):
        with (
            patch("transport.MAX_RESPONSE_BYTES", 2),
            patch("transport.http.client.HTTPSConnection") as connect,
        ):
            response = connect.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = b"{}"
            self.assertEqual(transport.request("example.invalid", "/", {}), {})
            response.read.return_value = b"{} "
            with self.assertRaisesRegex(ValueError, "too large"):
                transport.request("example.invalid", "/", {})
            response.read.assert_called_with(3)

    def test_entrypoint_emits_only_status(self):
        failure = transport.HTTPFailure(429)
        failure.args = ("example service detail",)
        with (
            patch("run.main", side_effect=failure),
            patch("sys.stderr", new_callable=io.StringIO) as output,
            self.assertRaises(SystemExit) as result,
        ):
            run.entrypoint("analyze")
        self.assertEqual(result.exception.code, 1)
        self.assertEqual(
            output.getvalue(),
            "Review could not complete (HTTP 429). Human review required.\n",
        )
