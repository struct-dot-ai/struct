"""Check the review progress indicators without posting to GitHub."""

import unittest
from unittest.mock import call, patch

import status
from test_review import AUTHOR, HEAD, Service, command


class Progress(unittest.TestCase):
    @patch("status.change")
    def test_only_authorized_requests_create_checks(self, change):
        api = Service()
        for request in (command(AUTHOR), command(head="c" * 40)):
            self.assertEqual(status.begin(api, request, "url"), {})
        change.assert_not_called()
        change.side_effect = [{"id": 6}, {"id": 7}]
        self.assertEqual(status.begin(api, command(), "url"),
                         {"head": HEAD, "check": 6, "reaction": 7})
        change.assert_has_calls([
            call("POST", "check-runs", name="PR Review", head_sha=HEAD,
                 status="in_progress", details_url="url"),
            call("POST", "issues/3/reactions", content="eyes"),
        ])

    @patch("status.change")
    def test_review_receipt_drives_completion(self, change):
        for result, state, expected in (
            ("success", "APPROVED", "success"),
            ("success", "COMMENTED", "success"),
            ("success", "CHANGES_REQUESTED", "success"),
            ("success", "", "cancelled"),
            ("cancelled", "", "cancelled"),
            ("failure", "", "failure"),
        ):
            with self.subTest(result=result, state=state):
                change.reset_mock()
                status.finish(3, "url", dict(CHECK_ID="6", REACTION_ID="7",
                                            REVIEW_STATE=state, JOB_RESULT=result))
                change.assert_any_call("PATCH", "check-runs/6", status="completed", conclusion=expected)
                change.assert_any_call("DELETE", "issues/3/reactions/7")
                calls = change.call_args_list
                self.assertEqual(call("POST", "issues/3/labels", labels=["ai-approved"]) in calls,
                                 state == "APPROVED")
                self.assertEqual(call("POST", "issues/3/reactions", content="+1") in calls,
                                 expected == "success")
                self.assertEqual(any(c.args[1] == "issues/3/comments" for c in calls),
                                 expected == "failure")
