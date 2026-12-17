"""Exercise real review control flow without external services or installation credentials."""

import copy
import json
import os
import tempfile
import unittest
from functools import partial
from pathlib import Path
from unittest.mock import patch

import context
import run
import transport
from findings import Revision, prepare, right_hunks

BASE, HEAD = "a" * 40, "b" * 40
BOT = "example[bot]"
REPO = {"id": 42, "full_name": context.REPOSITORY, "default_branch": "main"}
AUTHOR = {"login": "alex", "type": "User", "id": 4}
OWNER = {"login": "owner", "type": "User", "id": 5}
FILE = {
    "filename": "src/task.py",
    "status": "modified",
    "additions": 1,
    "deletions": 1,
    "patch": "@@ -5,2 +5,2 @@\n before\n-old\n+new",
}
PR = {
    "number": 3,
    "base": {"repo": REPO, "sha": BASE, "ref": "main"},
    "head": {"repo": REPO, "sha": HEAD},
    "state": "open",
    "draft": False,
    "user": AUTHOR,
    "title": "Restore a guarantee",
    "body": "Synthetic example",
    "changed_files": 1,
}


class Service:
    base = BASE
    event_id = "100"

    def __init__(self):
        self.main = BASE
        self.bases = {}
        self.pr = copy.deepcopy(PR)
        self.rows = {
            "pulls/3/reviews": [],
            "issues/3/comments": [],
            "pulls/3/comments": [],
            "pulls/3/files": [dict(FILE)],
        }
        self.roles = {"alex": "write", "owner": "maintain"}

    def get(self, path):
        if path == "pulls/3":
            return self.pr
        if path == "git/ref/heads/main":
            return {"object": {"sha": self.main}}
        if path.startswith("compare/"):
            return {"merge_base_commit": {"sha": self.bases[path]}}
        login = path.split("/")[1]
        return {
            "role_name": self.roles[login],
            "user": OWNER if login == "owner" else AUTHOR,
        }

    def pages(self, path):
        return self.rows[path]

    def discussion(self, number):
        return [], {"body": self.pr["body"], "lastEditedAt": None, "editor": None}

    def checks(self, head):
        return []


def command(user=OWNER, head=HEAD):
    return {
        "repository": REPO,
        "action": "created",
        "sender": user,
        "issue": {"number": 3, "pull_request": {}},
        "comment": {"id": 80, "user": user, "body": f"/review {head}"},
    }


def workflow_env(directory):
    path = directory / "event.json"
    path.write_text(json.dumps(command()))
    return {
        "STRUCT_REVIEW_MODE": "feedback",
        "GITHUB_EVENT_NAME": "issue_comment",
        "GITHUB_RUN_ATTEMPT": "1",
        "APP_SLUG": "example",
        "GITHUB_EVENT_PATH": str(path),
        "GITHUB_SHA": BASE,
        "GITHUB_RUN_ID": "100",
        "RUNNER_TEMP": str(directory),
        "GITHUB_OUTPUT": str(directory / "output"),
    }


class TrialEvents(unittest.TestCase):
    def test_collect_current_comment_for_both_origins(self):
        for repo_id in (REPO["id"], 100):
            with self.subTest(repo_id=repo_id), tempfile.TemporaryDirectory() as temp:
                api = Service()
                api.pr["head"]["repo"] = {"id": repo_id}
                directory = Path(temp)
                env = workflow_env(directory)
                with patch.dict(os.environ, env, clear=True), patch.object(
                    run, "GitHub", return_value=api
                ):
                    run.main("collect")
                packet = json.loads((directory / "packet.json").read_text())
                self.assertEqual(packet["head_sha"], HEAD)
                self.assertEqual(packet["trusted"], repo_id == REPO["id"])
                self.assertEqual((directory / "output").read_text(), "eligible=true\n")

    def test_only_new_comment_events_can_start_the_trial(self):
        for event in ("pull_request_target", "pull_request", "push", "workflow_dispatch"):
            with self.subTest(event=event):
                env = {"STRUCT_REVIEW_MODE": "feedback", "GITHUB_EVENT_NAME": event}
                with patch.dict(os.environ, env, clear=True), self.assertRaises(context.Skip):
                    run.main("collect")

    def test_trial_requires_feedback_mode_and_the_first_attempt(self):
        for mode, attempt in (("", "1"), ("feedback", "2")):
            with self.subTest(mode=mode, attempt=attempt):
                env = {
                    "STRUCT_REVIEW_MODE": mode,
                    "GITHUB_EVENT_NAME": "issue_comment",
                    "GITHUB_RUN_ATTEMPT": attempt,
                }
                with patch.dict(os.environ, env, clear=True), self.assertRaises(context.Skip):
                    run.main("collect")


class PacketBudget(unittest.TestCase):
    def setUp(self):
        self.api = Service()
        self.check = {"name": "scope", "url": "https://example.org/job", "conclusion": None}
        self.api.checks = lambda head: [dict(self.check)]
        self.enterContext(patch.object(run, "GitHub", return_value=self.api))
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(patch.object(
            run, "review_context", partial(context.review_context, root=self.root)
        ))

    def collect(self, error=None):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        env = workflow_env(directory)
        output = directory / "output"
        packet = directory / "packet.json"
        with patch.dict(os.environ, env, clear=True):
            if error:
                with self.assertRaisesRegex(ValueError, error):
                    run.main("collect")
                self.assertFalse(output.exists() or packet.exists())
                return
            run.main("collect")
        self.assertEqual(output.read_text(), "eligible=true\n")
        self.assertLessEqual(packet.stat().st_size, context.MAX_BYTES)
        self.directory = directory
        return json.loads(packet.read_text())

    def test_uncited_check_finishes_between_collection_and_delivery(self):
        from test_verdict import sample_result

        page = "engineering/product/task.md"
        source = (
            "---\ncovers:\n  - src/**\n---\n# Task\n"
            "[test](../../a.py#test_task) [helper](../../b.py) [more](../../c.py)"
        )
        base = '\n' * 4 + 'before\nold\n"quoted" \\ café\n'
        for path, text in {
            page: source,
            "src/task.py": base,
            "src/worker.py": base + "# padding\n" * 4000,
            "a.py": "def test_task(): pass\n" + "# padding\n" * 1000,
            "b.py": "# helper\n" * 20,
            "c.py": "# more\n" * 20,
        }.items():
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            (self.root / path).write_text(text)
        files = self.api.rows["pulls/3/files"]
        files.append(dict(FILE, filename="src/worker.py"))
        self.api.pr["changed_files"] = len(files)
        self.api.rows["issues/3/comments"].append(
            {"id": 7, "user": OWNER, "body": "Keep this.", "html_url": "example"}
        )

        # Keeping the cited excerpt after the changed paths fits exactly
        # with null, but would overflow once the check finishes.
        edge = self.collect()
        for path in ("b.py", "c.py"):
            del edge["base_content"][path]
            edge["omitted_files"].append(path)
        files[0]["patch"] += "x" * (context.MAX_BYTES - len(json.dumps(edge)))
        edge["files"] = files
        self.assertEqual(len(json.dumps(edge)), context.MAX_BYTES)
        self.assertLess(len(json.dumps(files)), context.MAX_BYTES)

        packet = self.collect()
        self.assertEqual(packet["base_content"], {page: source, "src/task.py": base})
        cited = edge["base_excerpts"].pop("a.py")
        self.assertIn("test_task", cited)
        self.assertEqual(packet, edge)
        self.assertEqual(set(packet["base_excerpts"]), {"src/worker.py"})
        self.assertEqual(packet["omitted_files"], ["src/worker.py", "a.py", "b.py", "c.py"])
        self.assertEqual(packet["checks"], [self.check])
        self.assertEqual(packet["files"], files)
        self.assertFalse(packet["incomplete"])
        self.assertEqual(packet["comments"][0]["body"], "Keep this.")
        self.assertEqual(self.collect(), packet)

        result = sample_result()
        (self.directory / "codex-output.json").write_text(json.dumps(result))
        env = workflow_env(self.directory)
        env.update(ISSUED_APP_SLUG="example", REVIEW_TOKEN="test")
        with patch.dict(os.environ, env, clear=True), patch.object(transport, "request") as send:
            run.main("validate")
            self.check["conclusion"] = "success"
            send.return_value = {"id": 9, "commit_id": HEAD, "state": "COMMENTED"}
            run.main("deliver")
            send.assert_called_once()
            fields = send.call_args.args[-1]
            self.assertEqual((fields["commit_id"], fields["event"]), (HEAD, "COMMENT"))
            self.assertIn(result["summary"], fields["body"])
        self.assertEqual(self.collect(), {**packet, "checks": [self.check]})
        self.check["conclusion"] = "action_required"
        self.assertEqual(self.collect(), {**packet, "checks": [self.check]})

        # Free exactly the conclusion growth. The next excerpt must now fit.
        growth = len(json.dumps("action_required")) - len(json.dumps(None))
        files[0]["patch"] = files[0]["patch"][:-growth]
        exact = self.collect()
        self.assertEqual(len(json.dumps(exact)), context.MAX_BYTES)
        self.assertEqual(exact["base_excerpts"]["a.py"], cited)

    def test_required_packet_uses_actual_check_size(self):
        packet = self.collect()
        self.api.pr["body"] += "x" * (context.MAX_BYTES - len(json.dumps(packet)))
        required = self.collect()
        self.assertEqual(len(json.dumps(required)), context.MAX_BYTES)
        self.assertEqual(required["checks"], [self.check])
        self.api.pr["body"] += "x"
        self.collect("Review context exceeds")
        self.api.rows["pulls/3/files"][0]["patch"] += "x" * context.MAX_BYTES
        self.collect("Diff exceeds")


class Flow(unittest.TestCase):
    def setUp(self):
        self.api = Service()
        self.event = command()
        self.event["comment"]["id"] = 79

    def collect(self, event=None):
        return context.review_context(self.api, event or self.event, BOT)

    def test_cached_base_with_same_diff_uses_current_policy_through_delivery(self):
        old = "d" * 40
        self.api.pr["base"]["sha"] = old
        for base in (BASE, old):
            self.api.bases[f"compare/{base}...{HEAD}?per_page=1"] = old
        revision, packet = self.collect(command())
        self.assertEqual((revision.base, packet["base_sha"]), (BASE, BASE))
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        receipt = {"id": 9, "commit_id": HEAD, "state": "COMMENTED"}
        self.assertEqual(run.deliver(self.api, command(), BOT, bundle, lambda *_: receipt), 9)
        self.assertEqual(self.api.pr["base"]["sha"], old)

    def test_cached_base_with_changed_or_unknown_diff_requires_update(self):
        old = "d" * 40
        self.api.pr["base"]["sha"] = old
        self.api.bases[f"compare/{old}...{HEAD}?per_page=1"] = old
        path = f"compare/{BASE}...{HEAD}?per_page=1"
        self.api.bases[path] = "e" * 40
        with self.assertRaisesRegex(context.Skip, "diff changed"):
            self.collect()
        self.api.bases[path] = "?"
        with self.assertRaises(ValueError):
            self.collect()

    def test_live_main_moves_while_pr_base_stays_cached(self):
        _, packet = self.collect()
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        self.api.main = "e" * 40
        with self.assertRaisesRegex(context.Skip, "Main changed"):
            run.deliver(self.api, self.event, BOT, bundle, self.fail)

    def test_main_advances_at_final_delivery_check(self):
        _, packet = self.collect()
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        get = self.api.get
        reads = 0

        def advance(path):
            nonlocal reads
            if path == "git/ref/heads/main":
                reads += 1
                if reads == 3:
                    self.api.main = "e" * 40
            return get(path)

        self.api.get = advance
        with self.assertRaisesRegex(context.Skip, "Main changed"):
            run.deliver(self.api, self.event, BOT, bundle, self.fail)

    def test_inactive_pr_skips_before_comparison(self):
        self.api.pr["base"]["sha"] = "c" * 40
        for draft, state in [(True, "open"), (False, "closed")]:
            self.api.pr.update(draft=draft, state=state)
            with self.assertRaisesRegex(context.Skip, "ready PR"):
                self.collect()

    def test_compare_races_stop_feedback(self):
        old = "d" * 40
        self.api.pr["base"]["sha"] = old
        for base in (BASE, old):
            self.api.bases[f"compare/{base}...{HEAD}?per_page=1"] = old
        get = self.api.get
        for target in ("main", "head"):
            self.api.main = BASE
            self.api.pr["head"]["sha"] = HEAD

            def advance(path):
                result = get(path)
                if path == f"compare/{BASE}...{HEAD}?per_page=1":
                    if target == "main":
                        self.api.main = "e" * 40
                    else:
                        self.api.pr["head"]["sha"] = "f" * 40
                return result

            self.api.get = advance
            with self.assertRaisesRegex(context.Skip, "changed"):
                context.current_pr(self.api, 3)

    def test_main_moves_at_post_reports_delivery(self):
        _, packet = self.collect()
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}

        def send(number, fields):
            self.api.main = "e" * 40
            return {"id": 9, "commit_id": HEAD, "state": "COMMENTED"}

        with self.assertRaisesRegex(context.Skip, "delivered.*Main changed"):
            run.deliver(self.api, self.event, BOT, bundle, send)

    def test_fork_needs_independent_authorization(self):
        self.api.pr["head"]["repo"] = {"id": 100}
        with self.assertRaises(context.Skip):
            self.collect({"repository": REPO, "action": "opened", "pull_request": self.api.pr})
        with self.assertRaises(context.Skip):
            self.collect(command(AUTHOR))
        _, packet = self.collect(command())
        self.assertFalse(packet["trusted"])

    def test_fork_request_does_not_authorize_the_next_push(self):
        self.api.pr["head"]["repo"] = {"id": 100}
        self.collect(command())
        self.api.pr["head"]["sha"] = "c" * 40
        with self.assertRaisesRegex(context.Skip, "maintainer request"):
            self.collect({"repository": REPO, "action": "synchronize", "pull_request": self.api.pr})

    def test_queued_request_cannot_follow_a_push_before_collection(self):
        self.api.pr["head"]["repo"] = {"id": 100}
        queued = command()
        new_head = "c" * 40
        self.api.pr["head"]["sha"] = new_head
        with self.assertRaisesRegex(context.Skip, "stale"):
            self.collect(queued)
        fresh = command(head=new_head)
        fresh["comment"]["id"] += 1
        self.api.rows["issues/3/comments"].append(fresh["comment"])
        _, packet = self.collect(fresh)
        self.assertEqual(packet["head_sha"], new_head)
        self.assertEqual(packet["comments"], [])

    def test_manual_command_rechecked_before_delivery(self):
        event = command()
        _, packet = self.collect(event)
        self.api.pr["head"]["sha"] = "c" * 40
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        with self.assertRaisesRegex(context.Skip, "stale"):
            run.deliver(self.api, event, BOT, bundle, self.fail)

    def test_write_marks_trusted_but_only_maintainers_can_request(self):
        _, packet = self.collect()
        self.assertTrue(packet["trusted"])
        with self.assertRaisesRegex(context.Skip, "maintainer"):
            self.collect(command(AUTHOR))
        self.api.roles["alex"] = "read"
        self.assertFalse(self.collect()[1]["trusted"])

    def test_no_paid_review_for_draft_or_stale_event(self):
        for key, value in [("draft", True), ("state", "closed")]:
            self.api.pr = copy.deepcopy(PR)
            self.api.pr[key] = value
            with self.assertRaises(context.Skip):
                self.collect(command())
        self.api.pr = copy.deepcopy(PR)
        self.api.pr["head"]["sha"] = "f" * 40
        with self.assertRaises(context.Skip):
            self.collect()

    def test_bare_request_binds_at_collection_and_rechecks_before_delivery(self):
        event = command()
        event["comment"]["body"] = "/review"
        event["comment"]["performed_via_github_app"] = {"id": 4}
        self.api.pr["head"]["repo"] = {"id": 100}
        revision, packet = self.collect(event)
        self.assertFalse(packet["trusted"])
        self.assertEqual(revision.head, HEAD)
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        self.api.pr["head"]["sha"] = "c" * 40
        with self.assertRaises(context.Skip):
            run.deliver(self.api, event, BOT, bundle, self.fail)
        self.api.roles["owner"] = "write"
        with self.assertRaisesRegex(context.Skip, "maintainer"):
            self.collect(event)

    def test_no_bot_loop_or_incidental_commands(self):
        for comment in (
            {"body": f"/review {HEAD[:12]}"},
            {"body": f"/review {HEAD}\nextra"},
            {"body": f"/review {HEAD} {BASE}"},
            {"body": "say /review"},
            {"body": "/review now"},
            {"user": AUTHOR},
        ):
            event = command()
            event["comment"].update(comment)
            with self.assertRaises(context.Skip):
                self.collect(event)
        with self.assertRaises(context.Skip):
            self.collect(command({**OWNER, "type": "Bot"}))

    def test_app_request_uses_current_sender_permissions(self):
        event = command()
        event["comment"]["performed_via_github_app"] = {"id": 4}
        for role in ("maintain", "admin"):
            self.api.roles["owner"] = role
            _, packet = self.collect(event)
            self.assertTrue(packet["trusted"])

        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        self.api.roles["owner"] = "write"
        with self.assertRaisesRegex(context.Skip, "maintainer"):
            run.deliver(self.api, event, BOT, bundle, self.fail)
        for role in ("write", "triage", "read", "none"):
            self.api.roles["owner"] = role
            with self.assertRaisesRegex(context.Skip, "maintainer"):
                self.collect(event)

        self.api.roles["owner"] = "admin"
        for actor in ({**OWNER, "type": "Bot"}, {**OWNER, "id": 151}):
            invalid = command(actor)
            invalid["comment"]["performed_via_github_app"] = {"id": 4}
            with self.assertRaises(context.Skip):
                self.collect(invalid)
        event["comment"]["user"] = AUTHOR
        with self.assertRaisesRegex(context.Skip, "Expected /review"):
            self.collect(event)

    def test_check_current_permissions_and_identity(self):
        for role in ["read", "triage", "write", "other"]:
            self.api.roles["owner"] = role
            with self.assertRaises(context.Skip):
                self.collect(command())
        self.api.roles["owner"] = "admin"
        with self.assertRaises(context.Skip):
            self.collect(command({**OWNER, "id": 151}))

    def test_comment_metadata(self):
        self.api.roles["alex"] = "admin"
        rows = self.api.rows["issues/3/comments"]
        for i, user in enumerate([OWNER, AUTHOR, OWNER, OWNER], 1):
            rows.append(
                {
                    "id": i,
                    "author_association": "MEMBER",
                    "body": "I confirm P1.",
                    "html_url": f"https://github.com/{context.REPOSITORY}/pull/3#issuecomment-{i}",
                    "user": user,
                }
            )
        rows[2]["performed_via_github_app"] = {"id": 1}
        rows[3]["author_association"] = "NONE"
        self.assertEqual(
            [c["maintainer"] for c in self.collect()[1]["comments"]],
            [True, True, False, False],
        )

    def test_author_confirmation_requires_current_role_and_direct_reply(self):
        note = {
            "id": 17,
            "author_association": "MEMBER",
            "body": "I confirm P1.",
            "html_url": f"https://github.com/{context.REPOSITORY}/pull/3#issuecomment-17",
            "user": AUTHOR,
        }
        self.api.rows["issues/3/comments"].append(note)

        def can_confirm():
            return self.collect()[1]["comments"][0]["maintainer"]

        for role in ("maintain", "admin", "write", "triage", "read", "none"):
            with self.subTest(role=role):
                self.api.roles["alex"] = role
                self.assertEqual(can_confirm(), role in {"maintain", "admin"})

        self.api.roles["alex"] = "maintain"
        note["performed_via_github_app"] = {"id": 4}
        self.assertFalse(can_confirm())
        del note["performed_via_github_app"]
        note["user"] = {**AUTHOR, "id": 151}
        self.assertFalse(can_confirm())

    def test_description_requires_current_maintainer_and_matching_editor(self):
        self.assertFalse(self.collect()[1]["maintainer_description"])
        self.api.roles["alex"] = "maintain"
        self.assertTrue(self.collect()[1]["maintainer_description"])
        for editor, expected in ((None, False), (OWNER, False), (AUTHOR, True)):
            meta = dict(body=PR["body"], lastEditedAt="2026-01-01T00:00:00Z",
                        editor={"databaseId": editor["id"]} if editor else None)
            with patch.object(self.api, "discussion", return_value=([], meta)):
                self.assertIs(self.collect()[1]["maintainer_description"], expected)
                meta["body"] = "Stale"
                self.assertFalse(self.collect()[1]["maintainer_description"])

    def test_push_during_review_and_context_change(self):
        _, packet = self.collect()
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}
        self.api.pr["body"] = "different evidence"
        with self.assertRaises(context.Skip):
            run.deliver(self.api, self.event, BOT, bundle, self.fail)
        self.api.pr["head"]["sha"] = "f" * 40
        with self.assertRaises(context.Skip):
            run.deliver(self.api, self.event, BOT, bundle, self.fail)
        with self.assertRaises(ValueError):
            Revision.from_pr(PR).check_current(self.api.pr)

    def test_replay_and_malformed_result_are_never_approval(self):
        _, packet = self.collect()
        bundle = {"fingerprint": run.fingerprint(packet), "result": {}}

        def send(number, fields):
            self.assertNotIn("event", fields)
            self.assertIn("Incomplete", fields["body"])
            row = {
                **fields,
                "id": 55,
                "user": {"type": "Bot", "login": BOT},
                "state": "COMMENTED",
            }
            self.api.rows["pulls/3/reviews"].append(row)
            return row

        self.assertEqual(run.deliver(self.api, self.event, BOT, bundle, send), 55)
        with self.assertRaises(context.Skip):
            self.collect()
        self.api.event_id = "101"
        with self.assertRaises(context.Skip):
            self.collect()
        self.assertEqual(self.collect(command())[1]["prior_review_id"], 55)

    def test_context_budget_preserves_diff_pages_and_discussion(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            page = "engineering/product/task.md"
            source = "---\ncovers:\n  - src/task.py\n---\n# Task\nSee [test](../../test.py)"
            (root / page).parent.mkdir(parents=True)
            (root / page).write_text(source)
            (root / "src").mkdir()
            (root / FILE["filename"]).write_text("old\n" * 10_000)
            (root / "test.py").write_text("assert task()\n" * 300)
            files = self.api.rows["pulls/3/files"]
            files[0]["patch"] += "x" * 316_000
            self.api.rows["issues/3/comments"].append(
                {"id": 7, "user": OWNER, "body": "Keep this.", "html_url": "example"}
            )

            def collect():
                return context.review_context(self.api, self.event, BOT, root=root)[1]

            packet = collect()
            self.assertLessEqual(len(json.dumps(packet)), context.MAX_BYTES)
            self.assertEqual(packet["files"], files)
            self.assertFalse(packet["incomplete"])
            self.assertEqual(packet["comments"][0]["body"], "Keep this.")
            self.assertEqual(packet["mapped_pages"][FILE["filename"]], [page])
            self.assertEqual(packet["base_content"], {page: source})
            self.assertIn(FILE["filename"], packet["base_excerpts"])
            self.assertEqual(packet["omitted_files"], [FILE["filename"], "test.py"])
            self.assertEqual(collect(), packet)

            # Leave exactly enough room for the required packet, including omissions.
            packet["base_excerpts"] = {}
            self.api.pr["body"] += "x" * (context.MAX_BYTES - len(json.dumps(packet)))
            required = collect()
            self.assertEqual(len(json.dumps(required)), context.MAX_BYTES)
            self.assertEqual(required["base_excerpts"], {})
            self.assertEqual(required["base_content"], {page: source})
            self.assertEqual(required["omitted_files"], packet["omitted_files"])
            self.api.pr["body"] += "x"
            with self.assertRaisesRegex(ValueError, "Review context exceeds"):
                collect()

    def test_oversized_diff_still_rejected(self):
        self.api.rows["pulls/3/files"][0]["patch"] = "x" * context.MAX_BYTES
        with self.assertRaisesRegex(ValueError, "Diff exceeds"):
            self.collect()

    def test_partial_files(self):
        self.api.pr["changed_files"] = 2
        with self.assertRaisesRegex(ValueError, "Incomplete"):
            self.collect()

    def test_outage_and_write_scope(self):
        with (
            patch.dict(os.environ, REVIEW_TOKEN="test"),
            patch("transport.request") as req,
        ):
            req.side_effect = TimeoutError
            fields = {"commit_id": HEAD, "comments": [], "body": "OK"}
            with self.assertRaises(TimeoutError):
                transport.publish(3, fields, approve=True)
            self.assertEqual(req.call_count, 1)
            self.assertEqual(req.call_args.args[-1]["event"], "APPROVE")
            req.side_effect = None
            transport.publish(3, {"commit_id": HEAD, "comments": [], "body": "OK"})
            self.assertEqual(req.call_args.args[-1]["event"], "COMMENT")
            with self.assertRaises(ValueError):
                transport.publish(
                    3,
                    {
                        "commit_id": HEAD,
                        "comments": [],
                        "body": "OK",
                        "event": "APPROVE",
                    },
                )

    def test_base_mapping_overrides_proposed_removal(self):
        with tempfile.TemporaryDirectory() as base:
            root = Path(base)
            page = root / "engineering/product/task.md"
            page.parent.mkdir(parents=True)
            page.write_text(
                "---\ncovers:\n  - src/task.py\n---\n# Task\nA prior guarantee."
            )
            data = context.references(
                root,
                [
                    FILE,
                    {"filename": "engineering/product/task.md", "status": "removed"},
                ],
            )
            self.assertEqual(
                data["mapped_pages"]["src/task.py"], ["engineering/product/task.md"]
            )
            self.assertIn(
                "A prior guarantee.",
                data["base_content"]["engineering/product/task.md"],
            )

    def test_diff_hunks(self):
        data = "@@ -1,2 +1,2 @@\n---literal\n+++literal\n ok\n@@ -10 +10 @@\n-old\n+new\n\\ No newline at end of file"
        self.assertEqual(right_hunks(data), [(1, 3, {1}), (10, 11, {10})])
        self.assertFalse(right_hunks(data.split("+new")[0]))
        self.assertFalse(right_hunks(None))
        findings = [
            {
                "path": FILE["filename"],
                "start_line": start,
                "line": end,
                "body": "Question",
            }
            for start, end in [(1, 1), (1, 10), (2, 2)]
        ]
        fields, elsewhere = prepare(
            Revision.from_pr(PR),
            PR,
            [{**FILE, "patch": data}],
            {"summary": "Check", "findings": findings},
        )
        self.assertEqual(fields["comments"][0]["line"], 1)
        self.assertEqual(elsewhere, findings[1:])

    def test_inline_deferred_and_summary_findings_are_each_delivered_once(self):
        from test_verdict import finding, sample_result

        result = sample_result()
        inline = dict(finding("INFO", FILE["filename"]), line=6, start_line=6)
        deferred = dict(inline, key="deferred", severity="WARNING", start_line=10,
                        line=12, body="Missing coverage on the failure path.")
        result["findings"] = [
            inline, deferred, dict(finding("INFO", ""), key="overall", body="Check the related guide."),
        ]
        revision, packet = self.collect()
        fields, approved, adverse = run.payload(revision, PR, packet, result, "1", policy=self.fail)
        self.assertTrue(adverse)
        self.assertFalse(approved)
        self.assertEqual(len(fields["comments"]), 1)
        self.assertEqual(fields["comments"][0]["body"], "ℹ️ **INFO** " + inline["body"])
        summary = fields["body"].split("<details>")[0]
        self.assertNotIn(inline["body"], fields["body"])
        self.assertEqual(summary.count("Check the related guide."), 1)
        self.assertEqual(summary.count(deferred["body"]), 1)
        self.assertIn("L10–12", summary)
        self.assertIn("⚠️ **WARNING**", summary)

    def test_cli_tests_and_docs_have_no_synthetic_code_findings(self):
        from test_verdict import cell, sample_result

        paths = ["cli/tests/routing.test.mjs", "cli/scripts/pack-smoke.mjs",
                 "docs/quickstart.mdx", "engineering/architecture/cli.md"]
        self.api.rows["pulls/3/files"] = [dict(FILE, filename=path) for path in paths]
        self.api.pr["changed_files"] = len(paths)
        revision, packet = self.collect()
        result = sample_result()
        result["summary"] = "Checked routing assertions and installed command coverage."
        row = result["requirements"][0]
        row["live"] = cell("na", "Only tests and examples changed. Routing is unchanged.")
        fields, approved, adverse = run.payload(revision, self.api.pr, packet, result, "1", policy=self.fail)
        self.assertFalse(approved or adverse)
        self.assertFalse(fields["comments"])
        self.assertEqual(fields["body"].split("<details>")[0].strip(), result["summary"])
        self.assertIn("Human review required", fields["body"])
        self.assertIn("N/A", fields["body"])
        self.assertNotIn("⚠️", fields["body"])
        self.assertNotIn("Changes requested", fields["body"])
        # Unverifiable positive claims also hold approval. Keep the reason
        # in the evidence table even when the affected paths are tests.
        row["live"] = cell("pass", "Observed a locally packed CLI but the revision is missing.")
        check, approved, adverse = run.payload(revision, self.api.pr, packet, result, "2", policy=self.fail)
        self.assertTrue(adverse)
        self.assertFalse(approved)
        summary, verification = check["body"].split("<details>")
        self.assertEqual(summary.strip(), result["summary"])
        self.assertIn("Unverified", verification)
        row["live"] = cell("na", "Only tests and examples changed. Routing is unchanged.")
        for change in ({"filename": "cli/src/router.mjs"},
                       {"status": "renamed", "previous_filename": "cli/src/router.mjs"}):
            with self.subTest(change=change):
                updated = copy.deepcopy(packet)
                updated["files"][0].update(change)
                _, approved, adverse = run.payload(revision, self.api.pr, updated, result, "2", policy=self.fail)
                self.assertFalse(approved)
                self.assertTrue(adverse)

    def test_confirmed_decision_gets_one_review_thread(self):
        from test_verdict import sample_result

        result = sample_result()
        result["requirements"][0].update(change="changed", decision_key="timeout")
        choice = {
            "key": "timeout",
            "kind": "product",
            "title": "Timeout",
            "before": "Fixed at five seconds",
            "after": "Configurable timeout, default 5 seconds",
            "confirmation_comment_id": 0,
            "confirmation_quote": "",
            "path": FILE["filename"],
            "line": 6,
        }
        result["decisions"] = [choice]
        revision, packet = self.collect()
        first = run.payload(revision, PR, packet, result, "1")
        self.assertEqual(len(first["comments"]), 1, first["body"][:260])
        self.assertIn("I confirm P1.", first["comments"][0]["body"])
        self.assertNotIn("I confirm P1.", first["body"])
        packet["previous"] = context.history(first["body"])["state"]
        again = run.payload(revision, PR, packet, result, "2")
        self.assertFalse(again["comments"])
        packet["comments"] = [
            {
                "author": "owner",
                "maintainer": True,
                "id": 124,
                "body": "I confirm P1.",
                "url": f"https://github.com/{context.REPOSITORY}/pull/3#issuecomment-124",
            }
        ]
        choice.update(confirmation_quote="I confirm P1.", confirmation_comment_id=124)
        done = run.payload(revision, PR, packet, result, "3")
        self.assertIn("Confirmed by owner", done["body"])
        self.assertFalse(done["comments"])
        packet["previous"] = context.history(done["body"])["state"]
        choice["after"] = "Configurable timeout, default 10 seconds"
        changed = run.payload(revision, PR, packet, result, "4")
        self.assertNotIn("Confirmed by owner", changed["body"])
        self.assertEqual(len(changed["comments"]), 1)

    def test_manual_comment_replay_and_distinct_request(self):
        event = command()
        rev, data = self.collect(event)
        fields = run.payload(rev, PR, data, {}, context.trigger_id(event))
        self.api.rows["pulls/3/reviews"].append(
            {
                **fields,
                "state": "COMMENTED",
                "id": 9,
                "user": {"login": BOT, "type": "Bot"},
            }
        )
        self.api.event_id = "new-run"
        with self.assertRaises(context.Skip):
            self.collect(event)
        event["comment"]["id"] += 1
        self.assertEqual(self.collect(event)[1]["prior_review_id"], 9)

    def test_push_at_delivery(self):
        _, packet = self.collect()

        def publish(number, fields):
            self.api.pr["head"]["sha"] = "d" * 40
            return {"id": 6, "commit_id": HEAD, "state": "COMMENTED"}

        with self.assertRaisesRegex(context.Skip, "superseded"):
            run.deliver(
                self.api,
                self.event,
                BOT,
                {"result": {}, "fingerprint": run.fingerprint(packet)},
                publish,
            )

    def test_cited_check_must_still_match(self):
        _, packet = self.collect()
        url = "https://github.com/struct-dot-ai/struct/actions/runs/123/job/456"
        row = {"url": url, "conclusion": "success"}
        packet["checks"] = [row]
        cited = {"summary": url + "#step:4:2"}
        before = run.fingerprint(packet, cited)
        other = run.fingerprint(packet, {})
        row["conclusion"] = "failure"
        self.assertNotEqual(before, run.fingerprint(packet, cited))
        self.assertEqual(other, run.fingerprint(packet, {}))

    def test_reply_bound_to_the_question_and_app(self):
        notes = self.api.rows["pulls/3/comments"]
        for i, login in enumerate([BOT, BOT, "unrelated[bot]"], 1):
            notes.append(
                {
                    "id": i,
                    "user": {"type": "Bot", "id": i + 50, "login": login},
                    "body": f"<!-- decision-v1:{str(i) * 64} -->",
                    "html_url": f"https://github.com/{context.REPOSITORY}/pull/3#discussion_r{i}",
                }
            )
            notes.append(
                {
                    "id": 10 + i,
                    "user": OWNER,
                    "body": "I confirm P1.",
                    "in_reply_to_id": i,
                    "html_url": f"https://github.com/{context.REPOSITORY}/pull/3#discussion_r{10 + i}",
                    "author_association": "MEMBER",
                }
            )
        _, packet = self.collect()
        replies = [n for n in packet["comments"] if n["maintainer"]]
        self.assertEqual(
            [n["decision_hash"] for n in replies], ["1" * 64, "2" * 64, ""]
        )

    def test_base_excerpts_retain_change_and_test_context(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            page = root / "engineering/product/task.md"
            page.parent.mkdir(parents=True)
            page.write_text(
                "---\ncovers:\n  - src/task.py\n---\n# Task\n\nSee the test `test_delay`.\n\nVerified by: [test.py](../../test.py)"
            )
            (root / "src").mkdir()
            (root / "src/task.py").write_text(
                "\n" * 4 + "timeout = 5\n" + "# padding\n" * 8000
            )
            (root / "test.py").write_text(
                "# padding\n" * 8000 + "def test_delay():\n    assert timeout == 5\n"
            )
            result = context.references(root, [FILE])
            self.assertIn("timeout = 5", result["base_excerpts"]["src/task.py"])
            self.assertIn("assert timeout == 5", result["base_excerpts"]["test.py"])
            self.assertEqual(set(result["omitted_files"]), {"src/task.py", "test.py"})

    def test_server_evidence_from_multiline_citation(self):
        packet = context.references(
            context.ROOT,
            [
                {
                    "filename": "crates/struct-server/src/main.rs",
                    "patch": "@@ -30 +30 @@",
                }
            ],
        )
        path = "crates/struct-server/tests/server.rs"
        selected = packet["base_content"].get(path) or packet["base_excerpts"].get(
            path, ""
        )
        self.assertIn("each_role_runs_only_its_own_part", selected)
