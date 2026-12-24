"""Check the one GitHub App whose PRs can earn an approval, from collection to delivery."""

import unittest
from unittest.mock import patch

import context
import run
from test_review import BASE, BOT, HEAD, OWNER, Service, command
from test_verdict import REPO, file, finding, sample_result, snapshot

CONTRACT = "contracts/cli/cloud.json"
SYNC = {"login": "struct-cli-contract-sync[bot]", "id": 372446801, "type": "Bot"}
GITHUB = {"login": "web-flow", "id": 19864447, "type": "User"}
PERSON = {"login": "alex", "id": 4, "type": "User"}
PUSHED = "c" * 40


def commit(author=SYNC, committer=GITHUB, verified=True):
    return dict(author=author, committer=committer, commit={"verification": {"verified": verified}})


class Refresh(Service):
    """Answer the pinned comparison. Service still refuses every other one."""

    def __init__(self):
        super().__init__()
        self.pr.update(user=dict(SYNC), body=snapshot()["description"])
        self.commits = {HEAD: [commit()]}
        self.unlisted = 0
        self.change(file(CONTRACT))

    def change(self, *files):
        self.rows["pulls/3/files"] = list(files)
        self.pr["changed_files"] = len(files)

    def get(self, path):
        for head, commits in self.commits.items():
            if path == f"compare/{BASE}...{head}":
                return dict(files=self.rows["pulls/3/files"], commits=commits,
                            total_commits=len(commits) + self.unlisted)
        return super().get(path)


class ContractSync(unittest.TestCase):
    def setUp(self):
        self.api = Refresh()
        self.sent = []

    def send(self, number, fields, *, approve=False, supersede=False):
        state = "APPROVED" if approve else "CHANGES_REQUESTED" if supersede else "COMMENTED"
        self.sent.append(dict(fields, id=50 + len(self.sent), state=state, user=dict(login=BOT, type="Bot")))
        self.api.rows["pulls/3/reviews"].append(self.sent[-1])
        return self.sent[-1]

    def review(self, result=None, *, before_delivery=lambda: None):
        event = command(head=self.api.pr["head"]["sha"])
        event["comment"]["id"] += len(self.sent)
        revision, packet = context.review_context(self.api, event, BOT)
        captured = run.capture(self.api, revision, packet)
        result = result or sample_result(head_sha=revision.head)
        bundle = dict(result=result, fingerprint=run.fingerprint(packet, result))
        before_delivery()
        with patch("run.moved_lines", return_value={CONTRACT: 2}):
            run.deliver(self.api, event, BOT, bundle, self.send, approvals=True, snapshot=(captured, packet))
        self.assertNotIn("Incomplete", self.sent[-1]["body"])
        return self.sent[-1]

    def assert_needs_a_person(self):
        review = self.review()
        self.assertEqual(review["state"], "COMMENTED")
        self.assertIn("External contributions require independent human review.", review["body"])
        self.assertIn("A human reviewer must approve this PR.", review["body"])

    def test_clean_refresh_is_approved_and_a_warning_is_not(self):
        warned = self.review(dict(sample_result(), findings=[finding(path=CONTRACT)]))
        self.assertEqual((warned["state"], len(warned["comments"])), ("COMMENTED", 1))
        self.assertNotIn("External contributions", warned["body"])
        clean = self.review()
        self.assertEqual(clean["state"], "APPROVED")
        self.assertNotIn("human reviewer", clean["body"])

    def test_only_this_account_on_a_branch_here(self):
        for case, change in {
            "another App": dict(user=dict(SYNC, login="dependabot[bot]", id=49699333)),
            "its name on another account": dict(user=dict(SYNC, id=77)),
            "its ID under another name": dict(user=dict(SYNC, login="example-sync[bot]")),
            "a person's account": dict(user=dict(SYNC, type="User")),
            "a fork": dict(head=dict(repo={"id": 100}, sha=HEAD)),
            "a deleted fork": dict(head=dict(repo=None, sha=HEAD)),
        }.items():
            with self.subTest(case=case):
                self.api = Refresh()
                self.api.pr.update(change)
                self.assert_needs_a_person()

    def test_every_commit_must_be_made_by_the_app(self):
        for case, commits in {
            "a person's commit on top": [commit(), commit(PERSON, PERSON, False)],
            "a person's commit underneath": [commit(PERSON, PERSON, False), commit()],
            "a person's edit on GitHub": [commit(), commit(PERSON)],
            "the App's name on an unsigned commit": [commit(committer=SYNC, verified=False)],
            "the App's name over a person's signature": [commit(committer=PERSON)],
            "GitHub's name without its signature": [commit(verified=False)],
            "an unknown author": [commit(None)],
            "an unknown committer": [commit(committer=None)],
            "no commits": [],
        }.items():
            with self.subTest(case=case):
                self.api = Refresh()
                self.api.commits[HEAD] = commits
                self.assert_needs_a_person()
        with self.subTest(case="more commits than GitHub listed"):
            self.api = Refresh()
            self.api.unlisted = 1
            self.assert_needs_a_person()

    def test_only_the_contract_may_change(self):
        for case, files in {
            "another file as well": [file(CONTRACT), file("cli/package.json")],
            "another file instead": [file("contracts/cli/core.json")],
            "another file moved there": [dict(file(CONTRACT), status="renamed",
                                              previous_filename="contracts/cli/core.json")],
            "the contract removed": [dict(file(CONTRACT), status="removed")],
        }.items():
            with self.subTest(case=case):
                self.api = Refresh()
                self.api.change(*files)
                self.assert_needs_a_person()

    def test_person_pushes_to_an_approved_branch_during_the_next_review(self):
        def push():
            self.api.pr["head"]["sha"] = PUSHED
            self.api.commits[PUSHED] = [commit(), commit(PERSON, PERSON, False)]

        self.assertEqual(self.review()["state"], "APPROVED")
        late = self.review(before_delivery=push)
        self.assertEqual((late["state"], late["commit_id"]), ("COMMENTED", HEAD))
        self.assertIn(f"Feedback on `{HEAD}` only.", late["body"])
        self.assert_needs_a_person()
        self.assertEqual(self.sent[-1]["commit_id"], PUSHED)

    def test_decision_still_needs_a_maintainer(self):
        quote = "I confirm Every process reports its coverage."
        self.api.pr["body"] += "\n" + quote
        result = sample_result()
        result["requirements"][0].update(change="changed", decision_key="coverage")
        choice = dict(key="coverage", kind="product", title="Process coverage", before="Optional",
                      after="Every process reports its coverage.", confirmation_comment_id=0,
                      confirmation_quote=quote, path=CONTRACT, line=1)
        pending = self.review(dict(result, decisions=[choice]))
        self.assertEqual(pending["state"], "COMMENTED")
        self.assertIn("A maintainer must confirm P1.", pending["body"])
        for number, user, state in ((124, SYNC, "COMMENTED"), (125, OWNER, "APPROVED")):
            with self.subTest(user=user["login"]):
                self.api.rows["issues/3/comments"].append(dict(
                    id=number, user=user, body=quote,
                    html_url=f"https://github.com/{REPO}/pull/3#issuecomment-{number}",
                ))
                answered = self.review(dict(result, decisions=[dict(choice, confirmation_comment_id=number)]))
                self.assertEqual(answered["state"], state)


if __name__ == "__main__":
    unittest.main()
