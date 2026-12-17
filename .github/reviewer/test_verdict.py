"""Offline review fixtures. Run unittest discovery from the repository root."""

import copy
import hashlib
import json
import unittest

from verdict import decision_hash, evaluate, observed_result

BASE = "a" * 40
HEAD = "b" * 40
PATH = "sdks/python/src/export.py"
REPO = "struct-dot-ai/struct"
STEP = f"https://github.com/{REPO}/actions/runs/123/job/456#step:3:1"
OBSERVATION = "Shutdown took 4.99 seconds and the receiver recorded one flush."
NATURAL = "Yes, keep the five-second default and allow the override."


def cell(status, detail):
    return {"status": status, "detail": detail}


def live_detail(head=HEAD, source="description", observed=OBSERVATION):
    return (
        f"Source: {source} | Head: {head} | Scenario: Installed SDK shutdown with a delayed receiver "
        f"| Expected: shutdown within five seconds | Observed: {observed}"
    )


def sample_result(base_sha=BASE, head_sha=HEAD):
    return {
        "base_sha": base_sha,
        "head_sha": head_sha,
        "summary": "The shutdown refactor preserves the five-second deadline.",
        "complete": True,
        "decisions": [],
        "requirements": [
            {
                "key": "default-timeout",
                "title": "Bound shutdown by the default deadline",
                "change": "preserved",
                "decision_key": "",
                "product": cell("accurate", "docs/export.md states the five-second default."),
                "architecture": cell("na", "No change to deadline ownership."),
                "code": cell("covered", f"{PATH} retains the timeout in shutdown()."),
                "tests": cell("pass", "test_shutdown_deadline asserts the elapsed time."),
                "live": cell("pass", live_detail(head_sha)),
            }
        ],
        "findings": [],
        "resolved": [],
    }


def file(path=PATH, lines=1):
    return {
        "filename": path,
        "status": "modified",
        "additions": lines,
        "deletions": 1,
        "patch": f"@@ -1 +1,{lines} @@\n-old\n" + "\n".join(["+new"] * lines),
    }


def snapshot(**changes):
    return {
        "repository": REPO,
        "number": 42,
        "author": "contributor",
        "trusted": True,
        "base_sha": BASE,
        "head_sha": HEAD,
        "files": [file()],
        "description": f"Installed {changes.get('head_sha', HEAD)}. {OBSERVATION}",
        "checks": [],
        "threads": [],
        "comments": [],
        "previous": {},
        **changes,
    }


def reply(text, number=123, **changes):
    return {
        "id": number,
        "author": "maintainer",
        "body": text,
        "maintainer": True,
        "url": f"https://github.com/{REPO}/pull/42#issuecomment-{number}",
        **changes,
    }


def finding(severity="WARNING", path=PATH):
    return {
        "key": "late-flush",
        "severity": severity,
        "path": path,
        "start_line": int(bool(path)),
        "line": int(bool(path)),
        "body": "Flush may outlast the timeout when the receiver stalls.",
    }


class PolicyTests(unittest.TestCase):
    def setUp(self):
        self.result = sample_result()
        self.row = self.result["requirements"][0]

    def test_routine_review_is_only_a_recommendation(self):
        for change in ("preserved", "restored"):
            self.row["change"] = change
            before = copy.deepcopy(self.result)
            output = evaluate(self.result, snapshot())
            self.assertEqual(output["verdict"], "APPROVE")
            self.assertEqual(output["findings"], [])
            for expected in (
                BASE,
                HEAD,
                "Product docs",
                "Architecture docs",
                "Live evidence",
                "<details><summary>Verification</summary>",
                "4.99 seconds",
            ):
                self.assertIn(expected, output["summary"])
            self.assertNotIn("| Decision |", output["summary"])
            self.assertEqual(self.result, before)
            self.assertEqual(output, evaluate(before, snapshot()))

    def test_eligibility_does_not_come_from_the_model(self):
        for change in (
            {"trusted": False},
            {"draft": True},
            {"incomplete": True},
            {"current_head_sha": "c" * 40},
            {"current_base_sha": "c" * 40},
            {"changed_files": 2},
            {"files": []},
            {"files": [file(), file()]},
            {"files": [dict(file(), patch=None)]},
            {"files": [dict(file(), deletions=8)]},
        ):
            with self.subTest(change=change):
                self.assertEqual(evaluate(self.result, snapshot(**change))["verdict"], "COMMENT")

    def test_truncated_hunk_and_incomplete_history(self):
        truncated = dict(file(), patch="@@ -1,2 +1,2 @@\n-old\n+new")
        self.assertEqual(evaluate(self.result, snapshot(files=[truncated]))["verdict"], "COMMENT")
        old = evaluate(self.result, snapshot())["state"]
        self.row["key"] = "unrelated"
        missing = evaluate(self.result, snapshot(previous=old))
        self.assertEqual(missing["verdict"], "COMMENT")
        self.assertEqual(missing["state"], old)
        self.assertIn("default-timeout", missing["summary"])

    def test_owned_paths_allow_bot_review_beside_code_owner_review(self):
        for path in (
            ".github/workflows/check.yml",
            "engineering/README.md",
            "AGENTS.md",
            ".husky/pre-commit",
            "turbo.json",
            "pnpm-workspace.yaml",
            ".github/CODEOWNERS",
            "image/Dockerfile",
            "bin/entrypoint.sh",
            "src/.env.test",
            "x.key",
            "x.p12",
            "x.pem",
            "x.pfx",
            "migrations/one.sql",
            "cli/src/auth/login.rs",
            "crates/struct-credentials/src/lib.rs",
        ):
            for item in (file(path), dict(file(), status="renamed", previous_filename=path)):
                with self.subTest(path=path):
                    data = snapshot(files=[item], moved_lines={item["filename"]: 2})
                    self.assertEqual(evaluate(self.result, data)["verdict"], "APPROVE")

    def test_path_labels_alone_do_not_withhold_approval(self):
        for path in ("cli/package.json", "src/oauth.ts", "scripts/publish.py",
                     "docs/runner.py", "engineering/product/server.md"):
            with self.subTest(path=path):
                self.assertEqual(evaluate(self.result, snapshot(files=[file(path)]))["verdict"], "APPROVE")

    def test_matching_subject_does_not_override_conflicting_counts(self):
        self.assertFalse(observed_result("receiver delivery", "receiver recorded 10 events",
                                         "receiver recorded 2 events"))

        for expected, observed in (
            ("The payload was accepted.", "The receiver rejected the payload."),
            ("receiver recorded <10 events", "receiver recorded 10 events"),
            ("receiver accepted 10 events", "receiver rejected 10 events"),
            ("receiver recorded ten events", "receiver recorded two events"),
        ):
            self.assertFalse(observed_result("receiver delivery", expected, observed))

    def test_moved_lines_floor_and_missing_measurement(self):
        for status in ("renamed", "copied"):
            move = dict(file("docs/moved.md"), status=status, previous_filename="src/old.py")
            for size, expected in ((1000, "APPROVE"), (1001, "COMMENT"), (None, "COMMENT")):
                with self.subTest(status=status, size=size):
                    measured = {} if size is None else {move["filename"]: size}
                    data = snapshot(files=[move], moved_lines=measured)
                    self.assertEqual(evaluate(self.result, data)["verdict"], expected)
            move.update(additions=501, deletions=500,
                        patch="@@ -1,500 +1,501 @@\n" + "-old\n" * 500 + "+new\n" * 501)
            data = snapshot(files=[move], moved_lines={move["filename"]: 900})
            self.assertIn("1,001 changed lines", evaluate(self.result, data)["summary"])

    def test_mixed_paths_exclude_verified_prose_only(self):
        for lines, expected in ((999, "APPROVE"), (1000, "COMMENT")):
            files = [file(lines=lines), file("docs/page.md", 1400)]
            data = snapshot(files=files, prose_files=["docs/page.md"])
            self.assertEqual(evaluate(self.result, data)["verdict"], expected)
            self.assertEqual(evaluate(self.result, snapshot(files=files))["verdict"], "COMMENT")

    def test_threshold_checks_both_paths_and_never_ignores_findings(self):
        for change, verdict in (
            (file("cli/package.json", 999), "APPROVE"),
            (file("cli/package.json", 1000), "COMMENT"),
            (file("docs/script.js", 999), "APPROVE"),
            (file("docs/script.js", 1000), "COMMENT"),
            (dict(file("docs/moved.rs", 1200), status="renamed", previous_filename="src/lib.rs"), "COMMENT"),
            (dict(file("docs/moved.md", 1200), status="renamed", previous_filename="src/lib.rs"), "COMMENT"),
            (dict(file("docs/moved.md", 1200), status="renamed", previous_filename="docs/run.sh"), "COMMENT"),
            (dict(file("docs/moved.md", 1200), status="copied", previous_filename="src/old.md"), "COMMENT"),
            (dict(file("docs/moved.md", 1200), status="renamed", previous_filename="docs/old.rst"), "APPROVE"),
            (dict(file("src/new.md", 1200), status="renamed", previous_filename="docs/old.md"), "COMMENT"),
            (dict(file("src/lib.rs", 1200), status="renamed", previous_filename="docs/moved.rs"), "COMMENT"),
            (file("engineering/product/cli.md", 1200), "COMMENT"),
            (file("external-docs/guide.md", 1200), "COMMENT"),
        ):
            with self.subTest(path=change["filename"], count=change["additions"]):
                # A regular text blob alone cannot exempt a script or a move.
                data = snapshot(files=[change], prose_files=[change["filename"]])
                self.assertEqual(evaluate(self.result, data)["verdict"], verdict)
                for level in ("WARNING", "ERROR"):
                    result = dict(self.result, findings=[finding(level, change["filename"])])
                    self.assertEqual(evaluate(result, data)["verdict"], "REQUEST_CHANGES")

    def test_non_documentation_lines_count(self):
        for path, lines, verdict in (
            (PATH, 999, "APPROVE"),
            (PATH, 1000, "COMMENT"),
            ("docs/prose.md", 999, "APPROVE"),
            ("docs/prose.md", 1000, "APPROVE"),
            ("docs/generated/list.md", 1000, "APPROVE"),
            ("docs/prose.mdx", 1000, "APPROVE"),
            ("docs/credentials.mdx", 1300, "APPROVE"),
            ("nested/docs/guide.md", 1300, "COMMENT"),
            ("engineering/architecture/cli.md", 1300, "COMMENT"),
            ("docs/runner.js", 1000, "COMMENT"),
            ("docs/runner.py", 1000, "COMMENT"),
            ("docs/notes.txt", 1000, "APPROVE"),
            ("docs/guide.rst", 1000, "APPROVE"),
            ("src/generated.rs", 1000, "COMMENT"),
        ):
            with self.subTest(path=path):
                output = evaluate(self.result, snapshot(files=[file(path, lines)], prose_files=[path]))
                self.assertEqual(output["verdict"], verdict)

    def test_inconclusive_or_malformed_results_are_not_actionable(self):
        for bad in (
            None,
            {},
            ["ok"],
            dict(self.result, verdict="APPROVE"),
            dict(self.result, complete=False),
            dict(self.result, routine=1),
            dict(self.result, base_sha="c" * 40),
            dict(self.result, head_sha="c" * 40),
            dict(self.result, requirements=[]),
            dict(self.result, summary="  "),
            dict(self.result, summary="<!-- fake -->"),
            dict(self.result, summary="x" * 2000),
            dict(self.result, risks=["safe"]),
            dict(self.result, findings=[finding("PASS")]),
            dict(self.result, findings=[dict(finding(), start_line=True)]),
            dict(self.result, findings=[dict(finding(), path="")]),
            dict(self.result, requirements=[self.row, self.row]),
            dict(self.result, requirements=[dict(self.row, live=cell("ok", "a green job"))]),
        ):
            with self.subTest(bad=bad):
                response = evaluate(bad, snapshot())
                self.assertEqual(response["verdict"], "COMMENT")
                self.assertFalse(response["findings"])
                self.assertIn("Incomplete", response["summary"])

    def test_no_approval_on_missing_docs_or_verification(self):
        for field in ("product", "architecture", "code", "tests", "live"):
            for status, detail in (
                ("missing", "No trace of the stalled receiver."),
                ("na", "No reason given."),
            ):
                if field == "architecture" and status == "na":
                    continue
                with self.subTest(field=field, status=status):
                    result = sample_result()
                    result["requirements"][0][field] = cell(status, detail)
                    output = evaluate(result, snapshot())
                    self.assertEqual(output["verdict"], "REQUEST_CHANGES")
                    self.assertIn("Evidence to check", output["summary"])
        for change in ("new", "changed", "removed", "architecture"):
            self.row["change"] = change
            self.assertEqual(evaluate(self.result, snapshot())["verdict"], "REQUEST_CHANGES")

    def test_missing_inputs_block_but_thread_state_alone_does_not(self):
        for key in ("description", "checks", "threads"):
            packet = snapshot()
            del packet[key]
            self.assertEqual(evaluate(self.result, packet)["verdict"], "COMMENT")
        packet = snapshot(threads=[{"isResolved": False, "isOutdated": True}])
        packet["omitted_files"] = [PATH]
        self.assertEqual(evaluate(self.result, packet)["verdict"], "APPROVE")
        with_finding = dict(self.result, findings=[finding()])
        self.assertEqual(evaluate(with_finding, packet)["verdict"], "REQUEST_CHANGES")
        packet["threads"][0]["isResolved"] = True
        self.assertEqual(evaluate(self.result, packet)["verdict"], "APPROVE")

    def test_matrix_gap_can_close_with_current_proof(self):
        self.row["live"] = cell(
            "missing", "Send two slow exports on Linux. Verify shutdown within five seconds."
        )
        first = evaluate(self.result, snapshot())
        self.assertEqual(first["verdict"], "REQUEST_CHANGES")
        self.assertIn("two slow exports", first["summary"])
        self.assertIn("environment", first["summary"])
        packet = snapshot(previous=first["state"], description=f"{HEAD} Build completed. {STEP}")
        for detail in (
            "CI green",
            HEAD + " all tests passed",
            "Stalled receiver at " + BASE,
            HEAD + " Build completed.",
            f"{HEAD} {STEP}",
            live_detail(),
            live_detail(observed="Build completed."),
            live_detail(source=STEP),
        ):
            self.row["live"] = cell("pass", detail)
            failed = evaluate(self.result, packet)
            self.assertEqual(failed["verdict"], "REQUEST_CHANGES")
            self.assertIn("live", failed["state"]["requirements"][0]["gaps"])
            self.assertNotIn("live evidence addressed", failed["summary"])
        self.assertIn(STEP, failed["summary"])
        packet["description"] = f"Installed the package at {HEAD}. {OBSERVATION}"
        second = evaluate(sample_result(), packet)
        self.assertEqual(second["verdict"], "APPROVE")
        self.assertIn("live evidence addressed", second["summary"])

    def test_plans_old_results_and_missed_deadlines_keep_the_gap_open(self):
        self.row["live"] = cell("missing", "Measure shutdown with a delayed receiver.")
        previous = evaluate(self.result, snapshot())["state"]
        for quote, body in (
            ("Shutdown timing will be measured tomorrow.", ""),
            ("Receiver timeout was not checked.", ""),
            ("Shutdown should have taken 4 seconds.", ""),
            ("Shutdown took 12 seconds.", ""),
            ("Shutdown took 5001 ms.", ""),
            ("Shutdown took 5,001 ms.", ""),
            ("Shutdown took 1 minute 4 seconds.", ""),
            ("Shutdown took more than 5 seconds.", ""),
            ("Shutdown took 4 seconds 50 minutes.", ""),
            ("Shutdown took 5.00000000000000001 seconds.", ""),
            ("Shutdown took 4 seconds or more.", ""),
            ("Shutdown took 4 seconds and later exceeded the limit.", ""),
            (OBSERVATION, f"{BASE} {OBSERVATION}\n{HEAD} No measurements taken."),
            (OBSERVATION, f"{HEAD} compared with {BASE}: {OBSERVATION}"),
            (OBSERVATION, f"{HEAD} Expected: {OBSERVATION}"),
            ("Shutdown took 4 seconds.", f"{HEAD} Shutdown took 12 seconds. Retry: Shutdown took 4 seconds."),
            (OBSERVATION, f"{HEAD} Shutdown failed after 9000 ms. Retry: {OBSERVATION}"),
            (OBSERVATION, f"{HEAD} 1 minute elapsed. {OBSERVATION}"),
            (OBSERVATION, f"{HEAD} {OBSERVATION} This was a prediction."),
            (OBSERVATION, f"{HEAD}0 {OBSERVATION}"),
        ):
            with self.subTest(quote=quote, body=body):
                self.row["live"] = cell("pass", live_detail(observed=quote))
                packet = snapshot(previous=previous, description=body or f"{HEAD} {quote}")
                result = evaluate(self.result, packet)
                self.assertEqual(result["verdict"], "REQUEST_CHANGES")
                self.assertIn("live", result["state"]["requirements"][0]["gaps"])
                self.assertNotIn("live evidence addressed", result["summary"])

        quote = "Shutdown took 5000 ms."
        self.row["live"] = cell("pass", live_detail(observed=quote))
        packet = snapshot(previous=previous, description=f"{BASE} Old result.\n{HEAD} {quote}")
        self.assertIn("live evidence addressed", evaluate(self.result, packet)["summary"])
        self.row["live"]["detail"] = self.row["live"]["detail"].replace("within", "under")
        self.assertEqual(evaluate(self.result, packet)["verdict"], "REQUEST_CHANGES")

    def test_only_the_requested_measurement_can_clear_a_deadline(self):
        self.row["live"] = cell("missing", "Measure shutdown with a delayed receiver.")
        previous = evaluate(self.result, snapshot())["state"]
        for expected, quote in (
            ("shutdown within five seconds", "Shutdown failed after 12 seconds but cleanup took 4 seconds."),
            ("shutdown within five seconds", "Cleanup took 4 seconds during shutdown."),
            ("shutdown within 5,000 ms", "Shutdown took 12 seconds."),
            ("shutdown within 5 seconds or 2 seconds for retries", "Shutdown took 4 seconds."),
            ("shutdown within 1 minute 4 seconds", "Shutdown took 70 seconds."),
            ("shutdown in under 2 seconds", "Shutdown took 12 seconds."),
            ("shutdown < 5s", "Shutdown took 12 seconds."),
        ):
            with self.subTest(expected=expected, quote=quote):
                detail = live_detail(observed=quote).replace("shutdown within five seconds", expected)
                self.row["live"] = cell("pass", detail)
                result = evaluate(self.result, snapshot(previous=previous, description=f"{HEAD} {quote}"))
                self.assertEqual(result["verdict"], "REQUEST_CHANGES")
                self.assertIn("live", result["state"]["requirements"][0]["gaps"])

    def test_receiver_outcome_requires_a_completed_observation(self):
        for quote, verdict in (
            ("Receiver output will be recorded.", "REQUEST_CHANGES"),
            ("Receiver output hasn't been recorded.", "REQUEST_CHANGES"),
            ("Receiver output verification scheduled.", "REQUEST_CHANGES"),
            ("Receiver recorded one flush.", "APPROVE"),
        ):
            with self.subTest(quote=quote):
                detail = live_detail(observed=quote).replace(
                    "shutdown within five seconds", "receiver records one flush"
                )
                self.row["live"] = cell("pass", detail)
                result = evaluate(self.result, snapshot(description=f"{HEAD} {quote}"))
                self.assertEqual(result["verdict"], verdict)

    def test_observation_and_current_revision_must_share_the_cited_source(self):
        packet = snapshot(description=f"Testing {HEAD}", comments=[reply(OBSERVATION)])
        for detail in (
            live_detail(),
            live_detail(source="comment-123"),
            live_detail(head=BASE),
            live_detail(source="comment-999"),
            live_detail(source=STEP),
        ):
            self.row["live"]["detail"] = detail
            self.assertEqual(evaluate(self.result, packet)["verdict"], "REQUEST_CHANGES")
        packet["comments"][0]["commit_id"] = HEAD
        self.row["live"]["detail"] = live_detail(source="comment-123")
        verified = evaluate(self.result, packet)
        self.assertEqual(verified["verdict"], "APPROVE")
        self.assertIn(packet["comments"][0]["url"], verified["summary"])
        packet["comments"][0]["commit_id"] = BASE
        self.assertEqual(evaluate(self.result, packet)["verdict"], "REQUEST_CHANGES")
        packet["description"] = f"{HEAD} {OBSERVATION}"
        for detail in (
            live_detail(head=BASE),
            live_detail(source=""),
            live_detail(observed="Shutdown took 5 seconds."),
            live_detail().replace("shutdown within five seconds", "tests passed"),
            live_detail().replace("Installed SDK shutdown with a delayed receiver", "green"),
        ):
            self.row["live"]["detail"] = detail
            self.assertEqual(evaluate(self.result, packet)["verdict"], "REQUEST_CHANGES")

    def test_step_link_is_preserved_but_does_not_supply_an_observation(self):
        self.row["live"]["detail"] = live_detail(source=STEP)
        for description in (STEP, OBSERVATION, f"{STEP}0 {OBSERVATION}"):
            self.assertEqual(
                evaluate(self.result, snapshot(description=description))["verdict"], "REQUEST_CHANGES"
            )
        job = {"url": STEP.split("#")[0], "conclusion": "success"}
        packet = snapshot(description=f"[receiver]({STEP}) {OBSERVATION}", checks=[job])
        passed = evaluate(self.result, packet)
        self.assertEqual(passed["verdict"], "APPROVE")
        self.assertIn(f"[source]({STEP})", passed["summary"])
        for description in (f"{STEP}\n{BASE} {OBSERVATION}", f"{STEP} {BASE} {OBSERVATION}"):
            output = evaluate(self.result, dict(packet, description=description))
            self.assertEqual(output["verdict"], "REQUEST_CHANGES")
        for checks in ([], [dict(job, conclusion="failure")], [dict(job, url=job["url"] + "0")]):
            self.assertEqual(
                evaluate(self.result, dict(packet, checks=checks))["verdict"], "REQUEST_CHANGES"
            )
        foreign = STEP.replace(REPO, "elsewhere/other")
        self.row["live"]["detail"] = live_detail(source=foreign)
        self.assertEqual(
            evaluate(self.result, snapshot(description=f"{foreign} {OBSERVATION}"))["verdict"],
            "REQUEST_CHANGES",
        )

    def test_scope_hold_does_not_report_missing_proof_as_resolved(self):
        packet = snapshot(files=[file("cli/tests/routing.test.mjs")])
        self.row["live"] = cell("missing", "Run the delayed receiver scenario.")
        previous = evaluate(self.result, packet)
        self.row["live"] = cell("na", "Only the routing test changed.")
        for _ in range(2):
            packet["previous"] = previous["state"]
            previous = evaluate(self.result, packet)
            self.assertEqual(previous["verdict"], "COMMENT")
            self.assertIn("live", previous["state"]["requirements"][0]["gaps"])
            self.assertNotIn("live evidence addressed", previous["summary"])
        packet["previous"] = previous["state"]
        self.row["live"] = cell("pass", live_detail())
        self.assertIn("live evidence addressed", evaluate(self.result, packet)["summary"])

    def test_docs_only_explains_runtime_exemption(self):
        self.row.update(
            change="non_behavioral",
            code=cell("na", "Only prose changed."),
            live=cell("na", "No changes to the runtime."),
            tests=cell("pass", "Checked links in the guide."),
        )
        self.assertEqual(
            evaluate(self.result, snapshot(files=[file("docs/export.md")]))["verdict"], "APPROVE"
        )

    def test_rename_of_code_to_docs_cannot_exempt_tests(self):
        self.row.update(change="non_behavioral", tests=cell("na", "No runnable documentation."))
        move = dict(file("docs/guide.mdx"), status="renamed", previous_filename="src/old.py")
        self.assertEqual(evaluate(self.result, snapshot(files=[move]))["verdict"], "REQUEST_CHANGES")

    def test_summary_only_and_inline_severities(self):
        for severity in ("INFO", "WARNING", "ERROR"):
            for path in ("", PATH):
                self.result["findings"] = [finding(severity, path)]
                output = evaluate(self.result, snapshot())
                self.assertEqual(output["verdict"], "APPROVE" if severity == "INFO" else "REQUEST_CHANGES")
                self.assertEqual(f"**{severity}**" in output["summary"], not path)
                self.assertEqual(len(output["findings"]), int(bool(path)))
                if path:
                    comment = output["findings"][0]
                    self.assertEqual(set(comment), {"path", "start_line", "line", "body"})
                    self.assertIn(f"**{severity}**", comment["body"])

    def test_large_incomplete_results_cannot_silently_lose_blockers(self):
        for count in (17, 50):
            findings = [dict(finding("ERROR"), key=f"problem-{i}", body="x" * 1250)
                        for i in range(count)]
            partial = dict(self.result, complete=False, findings=findings)
            response = evaluate(partial, snapshot(prior_approval=True))
            self.assertEqual(response["verdict"], "REQUEST_CHANGES")
            self.assertLessEqual(len(response["summary"].encode()), 32000)
            old = response["state"]
            self.assertEqual([f["key"] for f in old["findings"]], [f["key"] for f in findings])
            again = evaluate(self.result, snapshot(previous=old))
            self.assertEqual(again["verdict"], "REQUEST_CHANGES")
            if count == 50:
                more = dict(self.result, complete=False, findings=[finding()])
                over = evaluate(more, snapshot(previous=old))
                self.assertEqual(over["verdict"], "REQUEST_CHANGES")
                self.assertIn("review-overflow", over["summary"])
                again = evaluate(self.result, snapshot(previous=over["state"]))
                self.assertEqual(again["verdict"], "REQUEST_CHANGES")

    def test_omitted_decision_keeps_prior_state_and_ignores_resolutions(self):
        decision = dict(key="deadline", kind="product", title="Deadline", before="Fixed at 5s",
                        after="Configurable timeout", confirmation_comment_id=0, confirmation_quote="")
        first = dict(sample_result(), decisions=[decision], findings=[finding()])
        first["requirements"][0].update(change="changed", decision_key="deadline")
        old = evaluate(first, snapshot())["state"]
        self.assertEqual(old["decisions"][0]["id"], "P1")
        issue = dict(finding("ERROR"), key="new-error")
        result = dict(self.result, findings=[issue], resolved=[
            dict(key="late-flush", evidence="A later test exercises the stalled receiver."),
        ])
        output = evaluate(result, snapshot(previous=old))
        self.assertIn("Revisit **deadline**", output["summary"])
        self.assertEqual(output["verdict"], "REQUEST_CHANGES")
        self.assertEqual(output["state"], dict(old, findings=[finding(), issue]))

    def test_compact_info_history_preserves_the_prior_rule_and_error(self):
        self.row.update(change="changed", decision_key="deadline")
        self.result["decisions"] = [dict(
            key="deadline", kind="product", title="Deadline", before="Fixed at 5s",
            after="Configurable timeout", confirmation_comment_id=0, confirmation_quote="",
        )]
        old = evaluate(dict(self.result, findings=[finding("ERROR")]), snapshot())["state"]
        self.assertEqual(old["decisions"][0]["id"], "P1")
        self.result["findings"] = [
            dict(finding("INFO"), key=f"note-{i}", body="x" * 1250) for i in range(50)
        ]
        output = evaluate(self.result, snapshot(previous=old))
        self.assertEqual(output["verdict"], "REQUEST_CHANGES")
        self.assertEqual(output["state"], old)
        self.assertIn("note-49", output["details"])
        self.assertIn(finding("ERROR")["body"], output["details"])

    def test_invalid_matrix_cannot_hide_a_valid_warning(self):
        issue = dict(finding(), key=self.row["key"])
        response = evaluate(dict(self.result, findings=[issue]), snapshot())
        self.assertEqual(response["verdict"], "REQUEST_CHANGES")
        self.assertIn("Incomplete", response["summary"])

    def test_partial_reviews_retain_blockers_until_a_complete_resolution(self):
        resolution = [{"key": "late-flush", "evidence": "test_stalled_receiver now asserts the deadline."}]
        for summary_only in (True, False):
            for level in ("WARNING", "ERROR"):
                result = dict(self.result, complete=summary_only, findings=[finding(level)])
                first = evaluate(result, snapshot(summary_only=summary_only))
                self.assertEqual(first["verdict"], "REQUEST_CHANGES")
                self.assertEqual(first["state"]["requirements"], [])
                self.assertEqual(first["state"]["decisions"], [])
                prior = snapshot(previous=first["state"])
                partial = evaluate(dict(self.result, complete=False, resolved=resolution), prior)
                self.assertEqual(partial["state"], first["state"])
                for current in ([], [finding("INFO")]):
                    again = evaluate(dict(self.result, findings=current), prior)
                    self.assertEqual(again["verdict"], "REQUEST_CHANGES")
                    self.assertEqual(again["state"]["findings"], [finding(level)])
                done = evaluate(dict(self.result, resolved=resolution), prior)
                self.assertEqual(done["verdict"], "APPROVE")

    def test_partial_review_retains_prior_findings_and_requirements(self):
        old = evaluate(dict(self.result, findings=[finding("INFO")]), snapshot())["state"]
        result = dict(self.result, complete=False, findings=[finding("ERROR")])
        state = evaluate(result, snapshot(previous=old))["state"]
        self.assertEqual(state["requirements"], old["requirements"])
        self.assertEqual(state["findings"], [finding("ERROR")])
        self.assertEqual(evaluate(self.result, snapshot(previous=state))["verdict"], "REQUEST_CHANGES")

    def test_open_findings_survive_omissions_and_do_not_repeat_inline(self):
        self.result["findings"] = [finding()]
        old = evaluate(self.result, snapshot())["state"]
        for current in ([finding()], [], [finding("INFO")]):
            output = evaluate(dict(self.result, findings=current), snapshot(previous=old))
            self.assertFalse(output["findings"])
            self.assertEqual(output["verdict"], "REQUEST_CHANGES")
        resolved = [{"key": "late-flush", "evidence": "test_stalled_receiver now asserts the deadline."}]
        output = evaluate(dict(self.result, findings=[], resolved=resolved), snapshot(previous=old))
        self.assertIn("Resolved late-flush", output["summary"])
        self.assertEqual(output["verdict"], "APPROVE")
        self.assertFalse(output["state"]["findings"])

    def test_safe_rendering_and_scoped_history(self):
        url = f"https://github.com/{REPO}/actions/runs/123"
        self.row["title"] = "A | B\n@everyone <b> **APPROVE**"
        self.row["tests"]["detail"] = f"Receiver assertion {url}"
        output = evaluate(self.result, snapshot())
        self.assertIn(url, output["summary"])
        for token in ("@everyone", "<b>", "A | B", "**APPROVE**"):
            self.assertNotIn(token, output["summary"])
        state = json.loads(json.dumps(output["state"]))
        self.assertEqual(evaluate(None, snapshot(previous=state))["state"], state)
        for broken in ({"issued": {}}, dict(state, repository="different/project"), dict(state, number=43)):
            self.assertEqual(evaluate(self.result, snapshot(previous=broken))["verdict"], "COMMENT")


class ConfirmationTests(unittest.TestCase):
    def setUp(self):
        self.result = sample_result()
        self.decision = {
            "key": "custom-timeout",
            "kind": "product",
            "title": "Shutdown timeout",
            "before": "Fixed at five seconds",
            "after": "Configurable timeout, default 5 seconds",
            "confirmation_comment_id": 0,
            "confirmation_quote": "",
        }
        self.result["decisions"] = [self.decision]
        self.result["requirements"][0].update(change="changed", decision_key="custom-timeout")
        self.first = evaluate(self.result, snapshot())

    def review(self, comment, previous=None, *, quote=None, others=()):
        self.decision.update(
            confirmation_comment_id=comment["id"],
            confirmation_quote=comment["body"] if quote is None else quote,
        )
        return evaluate(
            self.result, snapshot(previous=previous or self.first["state"], comments=[comment, *others])
        )

    def test_ask_once_then_accept_both_explicit_forms(self):
        self.assertEqual(self.first["verdict"], "REQUEST_CHANGES")
        self.assertEqual(self.first["summary"].count("I confirm P1."), 1)
        pending = evaluate(self.result, snapshot(previous=self.first["state"]))
        self.assertEqual(pending["verdict"], "REQUEST_CHANGES")
        self.assertNotIn("I confirm P1.", pending["summary"])
        for text in ("I confirm P1.", NATURAL):
            with self.subTest(text=text):
                output = self.review(reply(text), pending["state"])
                self.assertEqual(output["verdict"], "APPROVE")
                self.assertIn(f"[Confirmed by maintainer]({reply(text)['url']})", output["summary"])
                self.assertNotIn(text, json.dumps(output["state"]))
                self.assertEqual(output["state"]["decisions"][0]["confirmation_comment_id"], 123)

    def test_consolidated_verbatim_confirmations(self):
        first = "Remove routine warnings; unclear intent prevents approval."
        second = "Only verified receipts count; labels never grant approval."
        q1, q2 = f"I confirm {first}", f"I confirm {second}"
        note = reply(f"**P1**\n\n{q1}\n\n**P2**\n\n{q2}")
        self.decision.update(after=first)
        self.result["decisions"].append(dict(
            self.decision, key="receipt", after=second,
            confirmation_comment_id=123, confirmation_quote=q2,
        ))
        output = self.review(note, quote=q1)
        self.assertEqual(output["verdict"], "APPROVE", output["summary"])
        self.assertEqual(
            [d["confirmation_comment_id"] for d in output["state"]["decisions"]],
            [123, 123],
        )

    def test_link_to_earlier_decision_and_separate_exact_confirmation(self):
        first = reply("I confirm P1.")
        prior = self.review(first)["state"]
        proposal = "Only verified receipts count, never labels."
        quote = f"I confirm {proposal}"
        self.result["decisions"].append(dict(
            self.decision, key="receipt", after=proposal,
            confirmation_comment_id=124, confirmation_quote=quote,
        ))
        body = f"P1 was confirmed earlier.\r\n\r\n**P2**\r\n\r\n{quote}"
        answer = self.review(first, prior, others=[reply(body, 124)])
        self.assertEqual(answer["verdict"], "APPROVE", answer["summary"])
        for change in ("\nI withdraw P1.", "\nHold off on P1.", " if the tests pass."):
            with self.subTest(change=change):
                out = self.review(first, prior, others=[reply(body + change, 124)])
                self.assertFalse(out["state"]["decisions"][0]["reply_hash"])
                self.assertEqual(out["verdict"], "REQUEST_CHANGES")

    def test_verbatim_confirmation_guards(self):
        after = "Remove the timeout only for idle clients"
        self.decision.update(after=after)
        prior = evaluate(self.result, snapshot())["state"]
        quote = f"I confirm {after}."
        for text in (quote, f"Yes, {after}."):
            self.assertEqual(self.review(reply(text), prior)["verdict"], "APPROVE")
        for text in (
            f"I do not confirm {after}.",
            f"I confirm {after} if tests pass.",
            f"I confirm {after}?",
            "I confirm Remove the timeout for idle clients.",
        ):
            with self.subTest(text=text):
                self.assertEqual(self.review(reply(text), prior)["verdict"], "REQUEST_CHANGES")
        for body in (f"{quote}\nI withdraw.", f"{quote}\n{quote}", f"```\n{quote}\n```"):
            self.assertEqual(self.review(reply(body), prior, quote=quote)["verdict"], "REQUEST_CHANGES")
        self.assertEqual(
            self.review(reply(quote), prior, others=[reply("I retract P1.", 124)])["verdict"],
            "REQUEST_CHANGES",
        )
        self.result["decisions"].append(dict(self.decision, key="duplicate"))
        self.assertNotIn("Confirmed by", self.review(reply(quote), prior)["summary"])

    def test_unrelated_negated_ambiguous_or_compound(self):
        for body in (
            "Yes.",
            "I confirm A1.",
            "I confirm P10.",
            "I do not confirm P1.",
            "I confirm P1 and P2.",
            "Yes, keep the five-second default but reject the override.",
            "Yes, keep the six-second default and allow the override.",
            "Yes, keep the five-second default and allow the override if tests pass.",
            "Yes, keep the five-second default and change the API key.",
            "Yes, keep the five-second default.",
            "Yes, allow the override.",
            "Yes, allow the override or keep the five-second default.",
            "Yes, keep the five-second default and allow the override. Also change the docs.",
            "Yes, keep the five-second default and allow the override?",
            "Yes, merge after CI.",
            "Maybe P1.",
            "I confirm P1. No, wait.",
        ):
            with self.subTest(body=body):
                self.assertEqual(self.review(reply(body))["verdict"], "REQUEST_CHANGES")

    def test_maintainer_author_can_confirm_but_cannot_self_approve(self):
        for kind, label, change in (("product", "P1", "changed"), ("architecture", "A1", "architecture")):
            with self.subTest(kind=kind):
                self.decision.update(kind=kind, confirmation_comment_id=0, confirmation_quote="")
                self.result["requirements"][0].update(
                    change=change, architecture=cell("accurate", "docs/design.md describes deadline ownership.")
                )
                pending = evaluate(self.result, snapshot())
                self.assertEqual(pending["verdict"], "REQUEST_CHANGES")
                note = reply(f"I confirm {label}.", author="contributor")
                confirmed = self.review(note, pending["state"])
                self.assertIn("Confirmed by contributor", confirmed["summary"])
                self.assertNotIn("Human review required", confirmed["summary"])
                self.assertEqual(confirmed["verdict"], "APPROVE")
                revoked = self.review(dict(note, maintainer=False), confirmed["state"])
                self.assertEqual(revoked["verdict"], "REQUEST_CHANGES")

    def test_description_and_comment_on_first_review_and_rereview(self):
        quote = "I confirm Configurable timeout, default 5 seconds."
        self.decision.update(confirmation_quote=quote)
        body = f"Change summary\n{quote}\n"
        packet = snapshot(maintainer_description=True)
        packet["description"] += "\n" + body
        for _ in range(2):
            outcome = evaluate(self.result, packet)
            self.assertEqual(outcome["verdict"], "APPROVE", outcome["summary"])
            self.assertIn("Confirmed by contributor in description", outcome["summary"])
            packet["previous"] = outcome["state"]
        for replacement in ("", "> " + quote, "```\n" + quote + "\n```", quote + "\nI withdraw.",
                            quote + "\nActually, I changed my mind."):
            changed = dict(packet, description=packet["description"].replace(body, replacement))
            self.assertEqual(evaluate(self.result, changed)["verdict"], "REQUEST_CHANGES")
        for extra in (dict(maintainer_description=False), dict(comments=[reply("I retract P1.")])):
            self.assertEqual(evaluate(self.result, dict(packet, **extra))["verdict"], "REQUEST_CHANGES")
        self.decision.update(confirmation_comment_id=123)
        self.assertEqual(evaluate(self.result, snapshot(comments=[reply(body)]))["verdict"], "APPROVE")
        self.decision.update(after="Configurable timeout, default 6 seconds", confirmation_comment_id=0)
        self.assertEqual(evaluate(self.result, packet)["verdict"], "REQUEST_CHANGES")

    def test_association_authority_and_comment_integrity(self):
        for changes in (
            {"author": "Contributor", "maintainer": False},
            {"author": "review[bot]"},
            {"maintainer": False},
            {"maintainer": "true"},
            {"url": reply("", 888)["url"]},
            {"url": reply("")["url"].replace("42#", "24#")},
            {"url": "https://example.org/pull/42#issuecomment-123"},
        ):
            self.assertEqual(self.review(reply(NATURAL, **changes))["verdict"], "REQUEST_CHANGES")
        self.assertEqual(self.review(reply(NATURAL), quote="Yes")["verdict"], "REQUEST_CHANGES")
        self.assertEqual(self.review(reply("I confirm P1."), quote=NATURAL)["verdict"], "REQUEST_CHANGES")

    def test_stale_or_edited_or_withdrawn_reply(self):
        note = reply(NATURAL)
        confirmed = self.review(note)["state"]
        self.assertIn("Confirmed by", self.review(note, confirmed)["summary"])
        self.assertEqual(self.review(reply("I confirm P1."), confirmed)["verdict"], "REQUEST_CHANGES")
        self.assertEqual(evaluate(self.result, snapshot(previous=confirmed))["verdict"], "REQUEST_CHANGES")
        withdrawal = reply("I withdraw my confirmation of P1.", 124)
        self.assertEqual(self.review(note, confirmed, others=[withdrawal])["verdict"], "REQUEST_CHANGES")
        self.decision.update(confirmation_comment_id=0, confirmation_quote="")
        self.assertEqual(
            evaluate(self.result, snapshot(previous=confirmed, comments=[note]))["verdict"],
            "REQUEST_CHANGES",
        )

    def test_old_reply_cannot_be_reused_or_silently_edited(self):
        note = reply("I confirm P1.")
        prior = evaluate(self.result, snapshot(comments=[note]))["state"]
        self.assertEqual(self.review(note, prior)["verdict"], "REQUEST_CHANGES")
        accepted = self.review(reply(NATURAL, 124), prior)
        self.assertIn("Confirmed by", accepted["summary"])
        edited = self.review(reply(NATURAL + " ", 124), accepted["state"])
        self.assertEqual(edited["verdict"], "REQUEST_CHANGES")
        self.assertNotIn("Confirmed by", edited["summary"])

    def test_independent_reply_sequences_and_withdrawal(self):
        previous = evaluate(self.result, snapshot(comments=[reply("Other discussion", 900)]))["state"]
        note = reply(
            "I confirm P1.",
            8,
            url=f"https://github.com/{REPO}/pull/42#discussion_r8",
            kind="inline",
            in_reply_to_id=7,
            decision_hash=decision_hash(self.decision),
        )
        confirmed = self.review(note, previous)
        self.assertIn(note["url"], confirmed["summary"])
        withdrawn = self.review(note, confirmed["state"], others=[reply("I retract P1.", 901)])
        self.assertEqual(withdrawn["verdict"], "REQUEST_CHANGES")

    def test_reply_to_superseded_thread_cannot_confirm_revised_decision(self):
        self.decision["after"] = "Default seven seconds"
        previous = evaluate(self.result, snapshot())["state"]
        roots = {101: decision_hash(self.decision)}
        self.decision["after"] = "Default nine seconds"
        current = evaluate(self.result, snapshot(previous=previous))["state"]
        fields = [
            "custom-timeout",
            "product",
            "Shutdown timeout",
            "Fixed at five seconds",
            "Default nine seconds",
        ]
        roots[102] = hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()
        self.assertEqual(roots[102], decision_hash(current["decisions"][0]))
        note = reply(
            "I confirm P1.",
            103,
            kind="inline",
            review_id=51,
            commit_id=HEAD,
            url=f"https://github.com/{REPO}/pull/42#discussion_r103",
        )
        for parent in (101, 102):
            moved = dict(note, in_reply_to_id=parent, decision_hash=roots[parent])
            result = self.review(moved, current)
            self.assertEqual("Confirmed by" in result["summary"], parent == 102)
        for extra in (
            {"in_reply_to_id": 102},
            {"in_reply_to_id": None, "decision_hash": roots[102]},
            {"in_reply_to_id": 101, "decision_hash": ""},
            {"kind": "issue", "decision_hash": roots[102]},
        ):
            self.assertEqual(self.review(dict(note, **extra), current)["verdict"], "REQUEST_CHANGES")

    def test_cross_channel_qualification_and_edit_order(self):
        before, now, after = ("2026-01-01T00:00:0" + str(n) + "Z" for n in range(3))
        note = reply("I confirm P1.", kind="issue", created_at=now, updated_at=now)
        prior = self.review(note)["state"]
        self.assertEqual(prior["decisions"][0]["confirmation_comment_id"], 123)
        inline = reply(
            "I no longer approve P1.",
            5,
            kind="inline",
            url=f"https://github.com/{REPO}/pull/42#discussion_r5",
        )
        for changes, active in (
            ({"created_at": before, "updated_at": before}, True),
            ({"created_at": before, "updated_at": after}, False),
            ({"created_at": after}, False),
            ({"created_at": now}, False),
            ({"created_at": "bad time"}, False),
            ({}, False),
            ({"created_at": after, "body": "No, the README typo is unrelated."}, True),
            ({"created_at": after, "body": "I withdraw my approval of A1."}, True),
            ({"created_at": after, "body": "I withdraw my approval."}, False),
            ({"created_at": after, "body": "No, keep the default timeout."}, False),
            ({"created_at": after, "maintainer": False}, True),
        ):
            with self.subTest(changes=changes):
                output = self.review(note, prior, others=[dict(inline, **changes)])
                self.assertEqual("Confirmed by" in output["summary"], active)
        edited = dict(note, updated_at=after)
        self.assertEqual(self.review(edited, prior)["verdict"], "REQUEST_CHANGES")

    def test_rerun_with_new_head_needs_current_evidence_but_not_a_new_decision(self):
        note = reply(NATURAL)
        previous = self.review(note)["state"]
        new_head = "c" * 40
        self.result["head_sha"] = new_head
        context = snapshot(previous=previous, comments=[note], head_sha=new_head)
        stale = evaluate(self.result, context)
        self.assertIn("Confirmed by", stale["summary"])
        self.assertIn("Unverified", stale["summary"])
        self.result["requirements"][0]["live"] = sample_result(BASE, new_head)["requirements"][0]["live"]
        refreshed = evaluate(self.result, context)
        self.assertIn("Confirmed by", refreshed["summary"])
        self.assertNotIn("Unverified", refreshed["summary"])

    def test_changed_proposal_requires_fresh_reply_even_with_same_id(self):
        note = reply("I confirm P1.")
        approved = self.review(note)["state"]
        self.decision["after"] = "Configurable timeout, default 10 seconds"
        changed = self.review(note, approved)
        self.assertEqual(changed["verdict"], "REQUEST_CHANGES")
        self.assertIn("I confirm P1.", changed["summary"])
        self.assertEqual(self.review(note, changed["state"])["verdict"], "REQUEST_CHANGES")
        renewed = self.review(reply("I confirm P1.", 124), changed["state"])
        self.assertIn("Confirmed by", renewed["summary"])

    def test_same_comment_withdrawal(self):
        quote = "I confirm Configurable timeout, default 5 seconds."
        for ending in ("Do not proceed.", "Don't proceed.", "Wait.", "Hold off."):
            self.assertEqual(self.review(reply(quote + "\n" + ending), quote=quote)["verdict"], "REQUEST_CHANGES")

    def test_revised_proposal_with_fresh_explicit_confirmation(self):
        self.decision["after"] = "Configurable timeout, default 10 seconds"
        note = reply("I confirm Configurable timeout, default 10 seconds.")
        self.assertEqual(self.review(note)["verdict"], "APPROVE")
        note["body"] += "\nActually, I changed my mind."
        self.assertEqual(self.review(note, quote=note["body"].splitlines()[0])["verdict"], "REQUEST_CHANGES")

    def test_decision_ids_stay_local_stable_and_independent(self):
        architecture = dict(
            self.decision,
            key="deadline",
            kind="architecture",
            title="Deadline owner",
            before="Each exporter",
            after="One deadline shared by exporters",
        )
        product = dict(self.decision, key="another-choice", title="Other choice")
        self.result["decisions"] = [architecture, product, self.decision]
        second = evaluate(self.result, snapshot(previous=self.first["state"]))
        ids = {d["key"]: d["id"] for d in second["state"]["decisions"]}
        self.assertEqual(ids, {"deadline": "A1", "custom-timeout": "P1", "another-choice": "P2"})
        self.assertNotIn("Confirmed by", self.review(reply(NATURAL), second["state"])["summary"])



    def test_review_must_refer_to_the_proposal_revision(self):
        note=reply("I confirm P1.", kind="review", commit_id=BASE,
                   url=f"https://github.com/{REPO}/pull/42#pullrequestreview-123")
        self.assertNotIn("Confirmed by",self.review(note)["summary"])
        note["commit_id"]=HEAD
        current=self.review(note)
        self.assertIn("Confirmed by",current["summary"])
        new="c"*40
        self.result["head_sha"]=new
        self.result["requirements"][0]["live"]=cell("pass",live_detail(new))
        retained=evaluate(self.result,snapshot(head_sha=new,comments=[note],previous=current["state"]))
        self.assertIn("Confirmed by",retained["summary"])

    def test_absent_and_unrelated_observations_cannot_close_a_live_gap(self):
        for quote in ("No receiver output was recorded.", "All 231 unit checks are green.",
                      "Receiver measurements pending.", "Three status LEDs blinked."):
            response=sample_result()
            response["requirements"][0]["live"]=cell("pass",live_detail(observed=quote))
            packet=snapshot(description=f"{HEAD} {quote}")
            result=evaluate(response, packet)
            self.assertIn("live",result["state"]["requirements"][0]["gaps"])


if __name__ == "__main__":
    unittest.main()
