"""What scripts/newest_packages.py reports about a package's tests."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import time
from pathlib import Path
from xml.sax.saxutils import quoteattr

import pytest

_spec = importlib.util.spec_from_file_location(
    "newest_packages", Path(__file__).resolve().parents[1] / "scripts" / "newest_packages.py"
)
assert _spec is not None and _spec.loader is not None
newest = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(newest)


@pytest.fixture(autouse=True)
def _known(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(newest, "KNOWN", {"pkg": {"test_known"}})


def _write(junit: Path, **results: str) -> None:
    cases = {"passed": "", "skipped": "<skipped/>"}
    junit.write_text("<testsuites>" + "".join(
        f"<testcase name={quoteattr(name)}>{cases.get(result, f'<failure message={quoteattr(result)}/>')}</testcase>"
        for name, result in results.items()
    ) + "</testsuites>")


def _judge(path: Path, code: int | None, **results: str) -> tuple[str, list[str]]:
    junit = path / "junit.xml"
    _write(junit, **results)
    return newest.judge("pkg", code, junit)


def test_a_known_failure_is_counted_and_not_reported(tmp_path: Path) -> None:
    assert _judge(tmp_path, 1, test_ok="passed", test_known="boom") == ("1 passed, 1 known to fail", [])
    assert _judge(tmp_path, 1, test_known="boom") == ("0 passed, 1 known to fail", [])


def test_a_new_failure_is_reported_next_to_a_known_one(tmp_path: Path) -> None:
    line, findings = _judge(tmp_path, 1, test_ok="passed", test_known="boom", test_new="TypeError: `x`\nmore")
    assert line == "1 passed, 1 known to fail, **1 to look at**"
    assert findings == ["`test_new` fails: `TypeError: 'x'`"]


def test_every_failure_is_named_when_no_test_passes(tmp_path: Path) -> None:
    line, findings = _judge(tmp_path, 1, test_known="boom", test_new="one", test_other="two")
    assert line == "0 passed, 1 known to fail, **2 to look at**"
    assert findings == ["`test_new` fails: `one`", "`test_other` fails: `two`"]


def test_a_known_failure_that_passes_again_is_reported(tmp_path: Path) -> None:
    assert _judge(tmp_path, 0, test_known="passed")[1] == ["`test_known` passes again. Take it out of `KNOWN`."]


@pytest.mark.parametrize("results", [{"test_known": "skipped"}, {}])
def test_a_known_failure_that_did_not_run_does_not_pass_again(tmp_path: Path, results: dict[str, str]) -> None:
    assert _judge(tmp_path, 0, test_ok="passed", **results)[1] == ["`test_known` is in `KNOWN`, but didn't run."]


@pytest.mark.parametrize(("code", "result"), [(None, "passed"), (2, "passed"), (1, "passed"), (0, "skipped")])
def test_tests_that_did_not_run_are_reported(tmp_path: Path, code: int | None, result: str) -> None:
    assert len(_judge(tmp_path, code, test_ok=result)[1]) == 1


def test_a_package_that_cannot_be_tested_does_not_stop_the_others(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    def newest_release(name: str) -> str:
        if name == "unknown":
            raise TimeoutError("timed out")
        return "1.0"

    def run_tests(package: str, version: str, junit: Path) -> int:
        if package == "cut":
            junit.write_text("<testsuites><testcase name=")
        elif package != "missing":
            _write(junit, test_a="boom" if package == "fails" else "passed")
        return int(package != "passes")

    monkeypatch.setattr(newest, "PACKAGES", dict.fromkeys(["fails", "unknown", "cut", "missing", "passes"], []))
    monkeypatch.setattr(newest, "newest_release", newest_release)
    monkeypatch.setattr(newest, "run_tests", run_tests)
    monkeypatch.setenv("GITHUB_OUTPUT", str(tmp_path / "output"))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(tmp_path / "summary"))

    assert newest.main([]) == 1

    assert "| passes | 1.0 | 1 passed |" in (tmp_path / "summary").read_text()
    for text in (capsys.readouterr().out, (tmp_path / "summary").read_text(), (tmp_path / "output").read_text()):
        assert "### fails 1.0\n- `test_a` fails: `boom`" in text
        assert "### unknown (unknown)\n- PyPI didn't say which release is the newest: `TimeoutError('timed out')`" in text
        assert "### cut 1.0\n- The tests couldn't be installed or started, or broke off (exit code 1)." in text
        assert "### missing 1.0\n- The tests couldn't be installed or started, or broke off (exit code 1)." in text


@pytest.mark.parametrize(("then", "code"), [("exit 0", 0), ("sleep 300", None)])
def test_nothing_the_tests_started_keeps_running(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, then: str, code: int | None
) -> None:
    uv = tmp_path / "uv"
    uv.write_text(f"#!/bin/sh\nsleep 300 &\necho $! > {tmp_path}/child\n{then}\n")
    uv.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)
    monkeypatch.setattr(newest, "PACKAGE_SECONDS", 2)

    assert newest.run_tests("mcp", "1.0", tmp_path / "junit.xml") == code

    def running() -> bool:
        pid = (tmp_path / "child").read_text().strip()
        state = subprocess.run(["ps", "-o", "stat=", "-p", pid], capture_output=True, text=True).stdout
        return state.strip()[:1] not in ("", "Z")

    deadline = time.monotonic() + 10
    while running() and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not running()


def test_only_another_failure_changes_the_last_line_of_the_message() -> None:
    def last(**findings: list[str]) -> str:
        return newest.message({name.replace("_", " "): found for name, found in findings.items()}).splitlines()[-1]

    first = last(pkg_1=["`test_new` fails: `one`"])
    assert first == last(pkg_2=["`test_new` fails: `two`"])
    assert first != last(pkg_2=["`test_new` fails: `two`", "`test_other` fails: `two`"])
    assert first != last(other_1=["`test_new` fails: `one`"])
