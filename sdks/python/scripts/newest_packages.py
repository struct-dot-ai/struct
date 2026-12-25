"""Run each AI package's tests on that package's newest release, one package at a time.

    python3 sdks/python/scripts/newest_packages.py        # every package
    python3 sdks/python/scripts/newest_packages.py mcp    # only this one

CI tests the SDK on locked versions, so it can't see what a new release breaks. This puts one
package's newest release on top of the locked environment and runs that package's tests. It fails
when a test that isn't in KNOWN fails, when a package can't be tested, and when a test in KNOWN
passes again: take it out in the pull request that fixes it.
.github/workflows/python-newest-packages.yml runs this every day.
"""

from __future__ import annotations

import hashlib
import json
import os
import signal
import subprocess
import sys
import tempfile
import urllib.request
import xml.etree.ElementTree as ET
from contextlib import suppress
from pathlib import Path

SDK = Path(__file__).resolve().parents[1]
TEST_SECONDS = 60
PACKAGE_SECONDS = 300

PACKAGES = {
    "ag2[openai]": ["ag2"],
    "anthropic": ["anthropic_raw_stream", "operation_details"],
    "autogen-agentchat": ["autogen"],
    "crewai[anthropic,google-genai]": ["crewai"],
    "google-adk": ["google_genai"],
    "google-genai": ["google_genai"],
    "langchain": ["langgraph"],
    "langchain-core": ["langchain", "langgraph"],
    "langgraph": ["langgraph"],
    "litellm[mcp]": ["litellm"],
    "llama-index-core": ["llamaindex"],
    "mcp": ["mcp"],
    "openai": [
        "openai_streaming", "openai_conformance", "openai_chat_conformance", "openai_structured_parse",
        "openai_deferred_lifecycle", "operation_details",
    ],
    "openai-agents": ["openai_agents"],
    "pydantic-ai-slim[openai]": ["pydantic_ai", "operation_details"],
}
# These need an older openai than the default environment has.
GROUPS = {"ag2": "test", "crewai": "test", "litellm": "openai2", "llama-index-core": "openai2"}

KNOWN = {
    "litellm": {
        # 1.115.0 refuses the HTTP client this test passes in.
        "test_responses_bridge_calls_get_one_span_with_usage",
        # From 1.108.1, streamed OpenAI calls aren't recorded.
        "test_the_openai_provider_path_is_one_span_and_one_record[False-True]",
        "test_the_openai_provider_path_is_one_span_and_one_record[True-True]",
    },
    # From 2.4.0, a tool call's span has no request ID.
    "mcp": {
        "test_a_raising_tracer_never_breaks_the_call",
        "test_a_stdio_server_receives_the_trace_context[ai-only]",
        "test_a_stdio_server_receives_the_trace_context[owned-full-app]",
        "test_broken_spans_never_break_the_call[end]",
        "test_broken_spans_never_break_the_call[set_attribute]",
        "test_broken_spans_never_break_the_call[set_status]",
        "test_the_wire_request_id_is_recorded",
    },
    # From 0.27.0, each run logs errors that aren't real.
    "openai-agents": {
        "test_a_raising_tracer_never_breaks_the_run",
        "test_abandoned_stream_ends_every_span_once_and_logs_nothing",
        "test_broken_spans_never_break_the_run[end]",
        "test_broken_spans_never_break_the_run[set_attribute]",
        "test_broken_spans_never_break_the_run[set_status]",
        "test_cancel_during_model_call_ends_spans_and_clears_suppression",
        "test_sse_endpoint_disconnect_mid_stream",
    },
}


def newest_release(name: str) -> str:
    with urllib.request.urlopen(f"https://pypi.org/pypi/{name}/json", timeout=30) as response:
        return json.load(response)["info"]["version"]


def run_tests(package: str, version: str, junit: Path) -> int | None:
    name = package.partition("[")[0]
    group = ["--no-default-groups", "--group", GROUPS[name]] if name in GROUPS else []
    command = [
        "uv", "run", "--isolated", "--locked", "--python", "3.12", *group, "--with", f"{package}=={version}",
        "--with", "pytest-timeout", "python", "-m", "pytest", "-q", "-p", "no:cacheprovider",
        f"--timeout={TEST_SECONDS}", f"--junitxml={junit}",
        *(f"tests/test_{file}.py" for file in PACKAGES[package]),
    ]
    process = subprocess.Popen(command, cwd=SDK, start_new_session=True)
    try:
        return process.wait(PACKAGE_SECONDS)
    except subprocess.TimeoutExpired:
        return None
    finally:
        # Tests can leave processes behind, also when they pass.
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def one_line(text: str) -> str:
    return text.partition("\n")[0][:200].replace("`", "'")


def judge(name: str, code: int | None, junit: Path) -> tuple[str, list[str]]:
    """A line for the table, and what a person has to look at."""
    try:
        cases = list(ET.parse(junit).iter("testcase"))
    except (FileNotFoundError, ET.ParseError):
        cases = []
    failed: dict[str, str] = {}
    passed: list[str] = []
    for case in cases:
        test = case.get("name", "")
        problem = next((child for child in case if child.tag in ("failure", "error")), None)
        if problem is not None:
            failed[test] = one_line(problem.get("message") or "")
        elif case.find("skipped") is None:
            passed.append(test)
    known = KNOWN.get(name, set())
    findings = [f"`{test}` fails: `{failed[test]}`" for test in sorted(failed.keys() - known)]
    if code is None:
        findings.append(f"The tests hadn't finished after {PACKAGE_SECONDS} seconds.")
    elif code != bool(failed) or not (passed or failed):  # pytest ends with 1 if a test failed, else with 0
        findings.append(f"The tests couldn't be installed or started, or broke off (exit code {code}). The log says why.")
    else:
        findings += [
            f"`{test}` passes again. Take it out of `KNOWN`." if test in passed else f"`{test}` is in `KNOWN`, but didn't run."
            for test in sorted(known - failed.keys())
        ]
    line = f"{len(passed)} passed"
    if failed.keys() & known:
        line += f", {len(failed.keys() & known)} known to fail"
    if findings:
        line += f", **{len(findings)} to look at**"
    return line, findings


def message(findings: dict[str, list[str]]) -> str:
    """The text of the issue. Its last line stays the same until something else breaks."""
    lines = ["The daily run of the Python SDK's tests on each AI package's newest release found this:"]
    for release, found in findings.items():
        lines += ["", f"### {release}", *(f"- {finding}" for finding in found[:10])]
        if len(found) > 10:
            lines.append(f"- and {len(found) - 10} more")
    packages = " ".join(release.split()[0] for release in findings)
    lines += [
        "",
        "A test that fails can mean that apps break or lose data once they update the package.",
        "",
        f"Repeat it with `python3 sdks/python/scripts/newest_packages.py {packages}`. "
        "If a fix has to wait, add the tests to `KNOWN` in that file.",
    ]
    same = sorted(release.split()[0] + finding.partition(": `")[0] for release, found in findings.items() for finding in found)
    return "\n".join([*lines, f"<!-- {hashlib.sha256(json.dumps(same).encode()).hexdigest()[:16]} -->"])


def main(only: list[str]) -> int:
    if unknown := set(only) - {package.partition("[")[0] for package in PACKAGES}:
        sys.exit(f"Not in PACKAGES: {', '.join(sorted(unknown))}")
    table = ["| Package | Newest release | Tests |", "| --- | --- | --- |"]
    findings: dict[str, list[str]] = {}
    for package in PACKAGES:
        name = package.partition("[")[0]
        if only and name not in only:
            continue
        try:
            version = newest_release(name)
        except Exception as error:
            version, line = "(unknown)", "**not tested**"
            found = [f"PyPI didn't say which release is the newest: `{one_line(repr(error))}`"]
        else:
            print(f"::group::{name} {version}", flush=True)
            with tempfile.TemporaryDirectory() as directory:
                junit = Path(directory) / "junit.xml"
                line, found = judge(name, run_tests(package, version, junit), junit)
            print("::endgroup::", flush=True)
        table.append(f"| {name} | {version} | {line} |")
        if found:
            findings[f"{name} {version}"] = found
    summary = "\n".join(table)
    if findings:
        summary += "\n\n" + message(findings)
        if output := os.environ.get("GITHUB_OUTPUT"):
            with open(output, "a") as file:
                file.write(f"message<<END_OF_MESSAGE\n{message(findings)}\nEND_OF_MESSAGE\n")
    print(summary)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        Path(path).write_text(summary + "\n")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
