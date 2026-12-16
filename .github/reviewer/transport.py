"""HTTP clients with fixed service origins, no redirects and no credential logging."""

import http.client
import json
import os
import re
import ssl
from pathlib import Path

from context import REPOSITORY


class HTTPFailure(RuntimeError):
    """Keep only the numeric status. Never log remote messages or service names."""

    def __init__(self, status):
        if type(status) is not int or not 100 <= status <= 599:
            raise ValueError("Invalid HTTP status")
        self.status = status
        super().__init__(f"HTTP {status}")


MAX_RESPONSE_BYTES = 16_000_000


def request(host, path, headers, body=None, *, timeout=45):
    conn = http.client.HTTPSConnection(
        host, timeout=timeout, context=ssl.create_default_context()
    )
    try:
        data = json.dumps(body).encode() if body is not None else None
        conn.request(
            "POST" if data else "GET",
            path,
            body=data,
            headers={
                "Content-Type": "application/json",
                "User-Agent": "Struct-Review",
                **headers,
            },
        )
        response = conn.getresponse()
        if response.status not in (200, 201):
            raise HTTPFailure(response.status)
        raw = response.read(MAX_RESPONSE_BYTES + 1)
        if len(raw) > MAX_RESPONSE_BYTES:
            raise ValueError("Response too large")
        return json.loads(raw)
    finally:
        conn.close()


class GitHub:
    def __init__(self, base, event_id, token):
        self.base = base
        self.event_id = event_id
        self.headers = {
            "Authorization": "Bearer " + token,
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
        }

    def get(self, path):
        return request("api.github.com", f"/repos/{REPOSITORY}/{path}", self.headers)

    def pages(self, path):
        rows = []
        for page in range(1, 32):
            batch = self.get(f"{path}?per_page=100&page={page}")
            rows.extend(batch)
            if len(batch) < 100:
                return rows
        raise ValueError("Too many records for complete review")

    def checks(self, head):
        runs = []
        for page in range(1, 11):
            result = self.get(f"commits/{head}/check-runs?per_page=100&page={page}")
            runs.extend(
                {
                    "name": row["name"],
                    "app": row["app"]["slug"],
                    "conclusion": row["conclusion"],
                    "url": row["html_url"],
                }
                for row in result["check_runs"]
                if row["head_sha"] == head
            )
            if len(result["check_runs"]) < 100:
                return runs
        raise ValueError("Too many check runs for complete review")

    def threads(self, number):
        data = request(
            "api.github.com",
            "/graphql",
            self.headers,
            {
                "query": """
            query ReviewThreads($number: Int!) {
              repository(owner: "struct-dot-ai", name: "struct") {
                pullRequest(number: $number) {
                  reviewThreads(first: 100) {
                    pageInfo { hasNextPage }
                    nodes { isResolved isOutdated path line comments(first: 1) { nodes { databaseId } } }
                  }
                }
              }
            }
            """,
                "variables": {"number": number},
            },
        )
        if data.get("errors"):
            raise RuntimeError("Could not check review threads")
        result = data["data"]["repository"]["pullRequest"]["reviewThreads"]
        if result["pageInfo"]["hasNextPage"]:
            raise ValueError("Too many review threads for complete review")
        return result["nodes"]


def provider_schema(schema):
    # Enforce format and size bounds locally. The endpoint accepts only a JSON Schema subset.
    unsupported = {
        "maxLength",
        "minLength",
        "pattern",
        "minimum",
        "maximum",
        "maxItems",
        "minItems",
    }
    if isinstance(schema, dict):
        return {
            k: provider_schema(v) for k, v in schema.items() if k not in unsupported
        }
    if isinstance(schema, list):
        return [provider_schema(v) for v in schema]
    return schema


def review_model(packet):
    resource = os.environ["AZURE_RESOURCE"]
    if not re.fullmatch("[a-zA-Z0-9-]{2,64}", resource):
        raise ValueError("Expected an Azure OpenAI resource name")
    directory = Path(__file__).parent
    prompt = (directory / "prompt.md").read_text()
    schema = json.loads((directory / "schema.json").read_text())
    decision = schema["$defs"]["decision"]
    decision["properties"].update(path={"type": "string"}, line={"type": "integer"})
    decision["required"].extend(["path", "line"])
    response = request(
        resource + ".openai.azure.com",
        "/openai/v1/responses",
        {"api-key": os.environ["AZURE_OPENAI_KEY"]},
        {
            "model": os.environ["AZURE_DEPLOYMENT"],
            "store": False,
            "instructions": prompt,
            "input": json.dumps(packet),
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "struct_review",
                    "strict": True,
                    "schema": provider_schema(schema),
                },
            },
        },
        timeout=600,
    )
    if response.get("status") != "completed" or response.get("error") is not None:
        raise RuntimeError("Incomplete model result")
    # Reasoning models may return reasoning items before the final message.
    # Never concatenate outputs, process tool calls or accept a partial review.
    messages = [item for item in response.get("output", []) if item.get("type") != "reasoning"]
    if (
        len(messages) != 1
        or messages[0].get("type") != "message"
        or messages[0].get("role") != "assistant"
        or messages[0].get("status") != "completed"
    ):
        raise ValueError("Expected one completed assistant message")
    content = messages[0]["content"]
    if len(content) != 1 or content[0].get("type") != "output_text":
        raise ValueError("Expected one structured text result")
    result = json.loads(content[0]["text"])
    if not isinstance(result, dict):
        raise ValueError("Expected a review object")
    return result


def publish(number, fields):
    # This is the only GitHub write. Feedback mode cannot approve, dismiss or merge.
    if (
        type(number) is not int
        or number < 1
        or set(fields) != {"commit_id", "body", "comments"}
    ):
        raise ValueError("Invalid review payload")
    return request(
        "api.github.com",
        f"/repos/{REPOSITORY}/pulls/{number}/reviews",
        {"Authorization": "Bearer " + os.environ["REVIEW_TOKEN"]},
        {**fields, "event": "COMMENT"},
    )
