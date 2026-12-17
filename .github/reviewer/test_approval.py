"""Exercise the review policy through to the GitHub receipt using synthetic data."""

import unittest
from unittest.mock import patch

import run
from findings import Revision
from test_review import BOT, PR, command
from test_verdict import HEAD, file, finding, sample_result, snapshot

RULES = [
    {"type": "pull_request", "parameters": {
        "required_approving_review_count": 1,
        "require_code_owner_review": True,
        "required_review_thread_resolution": True,
        "dismiss_stale_reviews_on_push": True,
    }},
    {"type": "required_status_checks", "parameters": {
        "required_status_checks": [{"context": "CI Status", "integration_id": 15368}],
    }},
]


JOB = "https://github.com/struct-dot-ai/struct/actions/runs/123/job/456"


class Delivery(unittest.TestCase):
    def submit(self, *, enabled=True, rules=RULES, result=None, receipt=None, **changes):
        changes.setdefault("checks", [{"name": "CI Status", "app_id": 15368,
                                      "url": "https://example.org/check", "conclusion": "success"},
                                     {"name": "parity / Python SDK (3.12)", "app_id": 15368,
                                      "url": JOB, "conclusion": "success"}])
        packet = snapshot(number=3, **changes)
        if result is None:
            result = sample_result()
            result["requirements"][0]["tests"]["detail"] += " Passed in " + JOB
        bundle = {"fingerprint": run.fingerprint(packet, result), "result": result}
        submitted = []

        class API:
            def get(self, path):
                if path != "rules/branches/main":
                    raise AssertionError(path)
                return rules

        def send(number, fields, *, approve=False, supersede=False):
            self.assertEqual(fields["commit_id"], HEAD)
            self.assertNotIn("event", fields)
            self.assertNotIn("Feedback only", fields["body"])
            self.assertNotIn("\nApproved\n", fields["body"])
            submitted.append("superseded" if supersede else approve)
            return {"state": receipt or ("APPROVED" if approve else "CHANGES_REQUESTED" if supersede else "COMMENTED"),
                    "commit_id": HEAD, "id": 20}

        current = dict(PR, changed_files=len(packet["files"]))
        with patch("run.delivery_files", return_value=packet), \
                patch("run.review_context", return_value=(Revision.from_pr(current), packet)), \
                patch("run.current_pr", return_value=current):
            self.assertEqual(run.deliver(API(), command(), BOT, bundle, send,
                                         approvals=enabled), 20)
        self.assertEqual(len(submitted), 1)
        return submitted[0]

    def test_routine_change_with_protections(self):
        self.assertTrue(self.submit())
        self.assertFalse(self.submit(enabled=False))
        self.assertFalse(self.submit(rules=[]))
        with self.assertRaisesRegex(ValueError, "receipt"):
            self.submit(receipt="COMMENTED")

    def test_clean_manifest_requires_protection_and_no_blocking_findings(self):
        path = "cli/package.json"
        result = sample_result()
        result["requirements"][0]["tests"]["detail"] += " Passed locally at this revision."
        self.assertTrue(self.submit(files=[file(path)], result=result))
        self.assertFalse(self.submit(files=[file(path)], result=result, rules=[]))
        for level in ("WARNING", "ERROR"):
            result["findings"] = [finding(level, path)]
            self.assertFalse(self.submit(files=[file(path)], result=result))

    def test_ruby_extension_job(self):
        packet = snapshot(files=[file("sdks/native/native/ruby-ext/src/lib.rs")],
                          checks=[{"name": "native / ruby-ext tests", "app_id": 15368,
                                   "url": JOB, "conclusion": "success"}])
        result = sample_result()
        result["requirements"][0]["tests"]["detail"] = "Ruby extension call passed " + JOB
        self.assertTrue(run.verified_tests(result, packet))
        packet["files"] = [file()]
        self.assertFalse(run.verified_tests(result, packet))

    def test_test_claim_and_administrative_holds(self):
        result = sample_result()
        self.assertFalse(self.submit(result=result, checks=[]))
        result["requirements"][0]["tests"]["detail"] += " Passed locally at this revision."
        self.assertTrue(self.submit(result=result, checks=[]))
        for name in ("licenses / licenses", "scope", "cli", "rust", "docs", "native / generic",
                     "sdk / node", "sdk / node-tests (vitest.config.ts)", "parity / Node 22 Observations",
                     "native / verify (arm64-darwin, Ruby 3.3)"):
            self.assertFalse(self.submit(checks=[
                {"name": "CI Status", "app_id": 15368, "url": "", "conclusion": "success"},
                {"name": name, "app_id": 15368, "url": JOB, "conclusion": "success"},
            ]))
        self.assertFalse(self.submit(prior_approval=True, rules=[]))
        self.assertFalse(self.submit(prior_approval=True, checks=[]))
        self.assertFalse(self.submit(checks=[{"name": "CI Status", "app_id": 15368,
                                              "url": JOB, "conclusion": "success"}]))

    def test_negative_outcomes_are_not_verified(self):
        for detail in ("has not passed locally", "hasn’t passed", "passed?"):
            result = sample_result()
            result["requirements"][0]["tests"]["detail"] = "test_shutdown_deadline " + detail
            self.assertFalse(self.submit(result=result, checks=[]))

    def test_later_warning_replaces_an_approval_on_the_same_commit(self):
        self.assertEqual(self.submit(prior_approval=True, result=dict(
            sample_result(), findings=[finding()])), "superseded")

    def test_incomplete_review_preserves_blocking_finding(self):
        result = dict(sample_result(), complete=False, findings=[finding("ERROR")])
        self.assertEqual(self.submit(prior_approval=True, result=result), "superseded")
        self.assertFalse(self.submit(result=result))

    def test_verification_hold_supersedes_previous_approval_on_same_head(self):
        result = sample_result()
        result["requirements"][0]["live"] = {
            "status": "na", "detail": "Only assertions for the existing route have changed.",
        }
        packet = dict(result=result, files=[file("cli/tests/routes.test.mjs")])
        self.assertFalse(self.submit(**packet))
        self.assertEqual(self.submit(**packet, prior_approval=True), "superseded")

    def test_head_change_before_approval_prevents_write(self):
        packet = snapshot(number=3, checks=[{"name": "CI Status", "app_id": 15368,
                                          "url": "", "conclusion": "success"},
                                         {"name": "sdk / native-and-python", "app_id": 15368,
                                          "url": JOB, "conclusion": "success"}])
        result = sample_result()
        result["requirements"][0]["tests"]["detail"] += " Passed in " + JOB
        bundle = {"fingerprint": run.fingerprint(packet, result), "result": result}
        newer = dict(PR, head=dict(PR["head"], sha="c" * 40))
        with patch("run.delivery_files", return_value=packet), \
                patch("run.review_context", return_value=(Revision.from_pr(PR), packet)), \
                patch("run.current_pr", side_effect=[PR, newer]), \
                patch("run.GitHub") as api, self.assertRaisesRegex(ValueError, "changed"):
            api.get.return_value = RULES
            run.deliver(api, command(), BOT, bundle, self.fail, approvals=True)

    def test_clean_review_can_precede_ci_and_thread_resolution(self):
        from test_verdict import cell
        result = sample_result()
        result["requirements"][0].update(
            change="non_behavioral", live=cell("na", "Only documentation changed."),
            tests=cell("na", "No runnable change to the page."),
            code=cell("na", "Only prose in an architecture guide changed."),
        )
        for checks in ([], [{"name": "CI Status", "app_id": 15368, "conclusion": None, "url": ""}]):
            self.assertTrue(self.submit(
                result=result, checks=checks, threads=[{"isResolved": False}],
                files=[file("docs/guide.mdx"), file("engineering/architecture/cli.md")],
            ))

    def test_ineligible_requests_only_comment(self):
        for change in (
            dict(checks=[]), dict(checks=[{"name": "CI Status", "app_id": 1, "url": "", "conclusion": "success"}]),
            dict(trusted=False), dict(incomplete=True), dict(description=""),
            dict(files=[file(".github/workflows/release.yml")]),
            dict(files=[file(lines=1000)]),
            dict(result=dict(sample_result(), findings=[finding()])),
            dict(result=dict(sample_result(), complete=False)),
            dict(result=dict(sample_result(), event="APPROVE")),
        ):
            with self.subTest(keys=list(change)):
                self.assertFalse(self.submit(**change))

    def test_revalidate_authority_and_cited_job_after_file_pagination(self):
        for case in ("unchanged", "unrelated", "cited", "requester", "confirmer"):
            with self.subTest(case=case):
                self.check_delivery_after_pagination(case)

    def check_delivery_after_pagination(self, case):
        from test_review import AUTHOR, Service
        from test_verdict import REPO, STEP

        job = dict(name="sdk / native-and-python", app_id=15368, conclusion="success",
                   url=STEP.split("#")[0])
        other = dict(job, url=job["url"] + "0", conclusion=None)

        class API(Service):
            def get(self, path):
                return RULES if path == "rules/branches/main" else super().get(path)

            def checks(self, head):
                if head != HEAD:
                    raise AssertionError("Wrong check revision")
                return [job.copy(), other.copy()]

            def pages(self, path):
                if path == "pulls/3/files":
                    if case == "cited":
                        job["conclusion"] = "failure"
                    elif case == "unrelated":
                        other["conclusion"] = "success"
                    elif case in ("requester", "confirmer"):
                        self.roles["owner" if case == "requester" else "alex"] = "write"
                return super().pages(path)

        api = API()
        api.pr["body"] = snapshot()["description"]
        api.roles["alex"] = "maintain"
        api.rows["pulls/3/files"] = [file()]
        proposal = "The SDK shuts down within five seconds"
        quote = f"I confirm {proposal}."
        api.rows["issues/3/comments"].append(dict(
            id=124, user=AUTHOR, body=quote, author_association="MEMBER",
            html_url=f"https://github.com/{REPO}/pull/3#issuecomment-124",
            performed_via_github_app={"id": 4},
        ))
        result = sample_result()
        requirement = result["requirements"][0]
        requirement.update(change="changed", decision_key="timeout")
        requirement["tests"]["detail"] = f"Shutdown test passed. {STEP}"
        result["decisions"] = [dict(
            key="timeout", kind="product", title="Shutdown deadline",
            before="Unbounded shutdown", after=proposal, confirmation_comment_id=124,
            confirmation_quote=quote, path=file()["filename"], line=1,
        )]
        event = command()
        _, metadata = run.review_context(api, event, BOT)
        bundle = dict(result=result, fingerprint=run.fingerprint(metadata, result))
        submissions, receipts = [], []

        def send(number, fields, *, approve=False):
            submissions.append(approve)
            return dict(id=77, state="APPROVED" if approve else "COMMENTED", commit_id=HEAD)

        args = (api, event, BOT, bundle, send)
        if case in ("unchanged", "unrelated"):
            run.deliver(*args, approvals=True, receipt=receipts.append)
            self.assertEqual((submissions, receipts), ([True], ["APPROVED"]))
        else:
            with self.assertRaises(run.Skip):
                run.deliver(*args, approvals=True, receipt=receipts.append)
            self.assertEqual((submissions, receipts), ([], []))

    def test_queued_request_sees_preceding_approval_and_supersedes_it(self):
        self.check_queued_review(omit_rule=False)

    def test_omitted_requirement_cannot_hide_new_error_after_approval(self):
        self.check_queued_review(omit_rule=True)

    def check_queued_review(self, *, omit_rule):
        from context import history
        from test_review import Service

        class API(Service):
            def get(self, path):
                return RULES if path == "rules/branches/main" else super().get(path)

        api = API()
        api.pr["body"] = snapshot()["description"]
        api.rows["pulls/3/files"] = [file()]
        first, second = command(), command()
        second["comment"]["id"] += 1
        reviews = api.rows["pulls/3/reviews"]

        def collect(event, findings, *, replace=False):
            _, data = run.review_context(api, event, BOT)
            result = dict(sample_result(), findings=findings)
            if replace:
                result["requirements"][0]["key"] = "replacement"
            result["requirements"][0]["tests"]["detail"] += " Passed locally at this revision."
            return {"fingerprint": run.fingerprint(data, result), "result": result}

        def send(number, fields, *, approve=False, supersede=False):
            state = "APPROVED" if approve else "CHANGES_REQUESTED" if supersede else "COMMENTED"
            receipt = dict(user=dict(login=BOT, type="Bot"), commit_id=HEAD, body=fields["body"],
                           state=state, id=50 + len(reviews))
            reviews.append(receipt)
            return receipt

        pending = collect(first, [])
        premature = collect(second, [finding()])
        run.deliver(api, first, BOT, pending, send, approvals=True)
        self.assertEqual(reviews[0]["state"], "APPROVED")
        # Even a response assembled ahead of the first receipt cannot
        # overwrite it. The actual queued job collects after that receipt.
        with self.assertRaises(run.Skip):
            run.deliver(api, second, BOT, premature, send, approvals=True)
        issue = finding("ERROR" if omit_rule else "WARNING")
        fresh = collect(second, [issue], replace=omit_rule)
        run.deliver(api, second, BOT, fresh, send, approvals=True)
        self.assertEqual([r["state"] for r in reviews], ["APPROVED", "CHANGES_REQUESTED"])
        if omit_rule:
            body = reviews[-1]["body"]
            self.assertIn("Revisit **default-timeout**", body)
            self.assertIn(issue["body"], body)
            self.assertIn(f"{issue['path']} L1", body)
            state = history(body)["state"]
            self.assertEqual(state["requirements"], history(reviews[0]["body"])["state"]["requirements"])
            self.assertEqual(state["findings"], [issue])
            third = command()
            third["comment"]["id"] += 2
            again = collect(third, [])
            run.deliver(api, third, BOT, again, send, approvals=True)
            self.assertEqual(reviews[-1]["state"], "COMMENTED")
            self.assertEqual(history(reviews[-1]["body"])["state"]["findings"], [issue])
