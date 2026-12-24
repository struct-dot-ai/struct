"""What scripts/newest_packages.py reports about a package's tests."""

from __future__ import annotations

import importlib.util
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


def _judge(path: Path, code: int | None, **results: str) -> tuple[str, list[str]]:
    cases = {"passed": "", "skipped": "<skipped/>"}
    junit = path / "junit.xml"
    junit.write_text("<testsuites>" + "".join(
        f"<testcase name={quoteattr(name)}>{cases.get(result, f'<failure message={quoteattr(result)}/>')}</testcase>"
        for name, result in results.items()
    ) + "</testsuites>")
    return newest.judge("pkg", code, junit)


def test_a_known_failure_is_counted_and_not_reported(tmp_path: Path) -> None:
    assert _judge(tmp_path, 1, test_ok="passed", test_known="boom") == ("1 passed, 1 known to fail", [])


def test_a_new_failure_is_reported_next_to_a_known_one(tmp_path: Path) -> None:
    line, findings = _judge(tmp_path, 1, test_ok="passed", test_known="boom", test_new="TypeError: `x`\nmore")
    assert line == "1 passed, 1 known to fail, **1 to look at**"
    assert findings == ["`test_new` fails: `TypeError: 'x'`"]


def test_a_known_failure_that_passes_again_is_reported(tmp_path: Path) -> None:
    assert _judge(tmp_path, 0, test_known="passed")[1] == ["`test_known` passes again. Take it out of `KNOWN`."]


@pytest.mark.parametrize(("code", "result"), [(None, "passed"), (2, "passed"), (0, "skipped")])
def test_tests_that_did_not_run_are_reported(tmp_path: Path, code: int | None, result: str) -> None:
    assert len(_judge(tmp_path, code, test_ok=result, test_known="boom")[1]) == 1


def test_only_another_failure_changes_the_last_line_of_the_message() -> None:
    def last(**findings: list[str]) -> str:
        return newest.message({name.replace("_", " "): found for name, found in findings.items()}).splitlines()[-1]

    first = last(pkg_1=["`test_new` fails: `one`"])
    assert first == last(pkg_2=["`test_new` fails: `two`"])
    assert first != last(pkg_2=["`test_new` fails: `two`", "`test_other` fails: `two`"])
    assert first != last(other_1=["`test_new` fails: `one`"])
