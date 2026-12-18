"""Authenticate the request and capture GitHub metadata for a read-only Git review."""

import base64
import hashlib
import json
from pathlib import Path
import re
import runpy

from findings import Revision, SHA
from mapper import map_changes

REPOSITORY = "struct-dot-ai/struct"
MAINTAINERS = {"admin", "maintain"}
TRUSTED = MAINTAINERS | {"write"}
MARKER = re.compile(r"<!-- struct-review-v1:([A-Za-z0-9_-]+=*) -->$")
COMMAND = re.compile(rf"/review(?: ({SHA.pattern}))?")


class Skip(Exception):
    """A legitimate event for which no paid review is needed."""

    def __init__(self, message, code="inputs"):
        super().__init__(message)
        self.code = code


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def history(body):
    match = MARKER.search(body.strip())
    return json.loads(base64.urlsafe_b64decode(match[1])) if match else None


def trigger_id(event):
    return f"command-{event['repository']['id']}-{event['issue']['number']}-{int(event['comment']['id'])}"


def ready_pr(api, number):
    pr = api.get(f"pulls/{number}")
    if (pr["base"]["ref"] != "main" or pr["number"] != number
            or pr["draft"] or pr["state"] != "open"):
        raise Skip("Not an open, ready PR to main", "inactive")
    return pr


def unchanged_scope(api, pr, current):
    """Only accept a verified fast-forward outside the reviewed components."""
    delta = api.get(f"compare/{api.base}...{current}?per_page=1")
    files = delta.get("files", [])
    # The compare API truncates at 300. An absent or ambiguous list proves nothing.
    if (delta.get("status") != "ahead" or delta["merge_base_commit"]["sha"] != api.base
            or not 0 < len(files) < 300 or not 0 < pr["changed_files"] < 3000):
        return False
    proposed = api.pages(f"pulls/{pr['number']}/files")
    if len(proposed) != pr["changed_files"]:
        return False

    def paths(changes):
        result = set()
        for row in changes:
            if row.get("status") not in {"added", "modified", "removed", "renamed", "copied"}:
                return set()
            if row["status"] in {"renamed", "copied"} and not row.get("previous_filename"):
                return set()
            for name in (row["filename"], row.get("previous_filename", row["filename"])):
                root, _, rest = name.partition("/")
                if not root or not rest:
                    return set()
                result.add(name)
        return result

    changed, reviewed = paths(files), paths(proposed)
    # Unknown roots, shared contracts, policy and engineering docs need a fresh pass.
    if not changed or not reviewed or not all(name.startswith((
        "cli/", "sdks/", "crates/", "web/", "docs/", "docs-tests/", "image/",
    )) for name in changed):
        return False
    # A proposed engineering page can add or remove mappings. We cannot
    # establish independence from the trusted checkout alone in that case.
    if any(name.startswith("engineering/") for name in reviewed):
        return False
    if {name.split("/")[0] for name in changed} & {name.split("/")[0] for name in reviewed}:
        return False
    # Match CI's cross-directory dependencies, including offline CLI topics
    # and the Rust API. Load only the helper from the pinned trusted checkout.
    root = Path(__file__).resolve().parents[2]
    scope = runpy.run_path(str(root / ".github/scripts/ci_scope.py"))["scope"]

    # The FAQ documents CLI signup and workspace activation. Even though
    # CI treats it as site content, it is independent only of SDK work.
    faq = "docs/help/faq.mdx"

    def consumers(names):
        jobs = set(scope(names))
        if faq in names:
            jobs.update(("cli", "standalone-image"))
        # Self-hosting guides describe the image, its embedded web app and
        # Rust services. For example, the recovery SQL depends on the lock
        # table in struct-telemetry and is checked by the image smoke test.
        if any(name.startswith(("web/", "image/", "crates/", "docs/self-hosting/")) for name in names):
            jobs.add("standalone-image")
        return jobs

    if not consumers(changed).isdisjoint(consumers(reviewed)):
        return False
    # A guide and its implementation can share a rule without sharing a
    # build. Only use mappings from the pinned trusted checkout, including
    # explicit links and both sides of moves. Never read proposed files.
    pages = map_changes(root, sorted(changed | reviewed))
    # Missing documentation mappings do not demonstrate independence.
    # Changelogs and guides can specify defaults that their build skips.
    for name, rules in pages.items():
        if name.startswith("docs/") and not rules:
            other = changed if name in reviewed else reviewed
            if name != faq or not all(path.startswith("sdks/") for path in other):
                return False
    main_rules = {page for name in changed for page in pages[name]}
    return all(main_rules.isdisjoint(pages[name]) for name in reviewed)


def current_pr(api, number):
    """Keep the reviewed checkout pinned, including when GitHub caches base.sha."""
    def live_main():
        sha = api.get("git/ref/heads/main")["object"]["sha"]
        if not SHA.fullmatch(sha):
            raise ValueError("Invalid main revision")
        return sha

    pr = ready_pr(api, number)
    revision = Revision.from_pr(pr)
    current = live_main()
    if revision.base == current == api.base:
        return pr
    if current != api.base and not unchanged_scope(api, pr, current):
        raise Skip("Main changed in shared or reviewed files.", "base")

    def merge_base(base):
        result = api.get(f"compare/{base}...{revision.head}?per_page=1")
        commit = result["merge_base_commit"]["sha"]
        if not SHA.fullmatch(commit):
            raise ValueError("Invalid comparison merge base")
        return commit

    if len({merge_base(base) for base in {revision.base, current, api.base}}) != 1:
        raise Skip("The PR diff changed. Update the branch and request another review.", "diff")
    pr = ready_pr(api, number)
    if revision != Revision.from_pr(pr) or live_main() != current:
        raise Skip("The PR or main changed during comparison", "inputs")
    return {**pr, "base": {**pr["base"], "sha": api.base}}


def requester(api, event):
    repo = event["repository"]
    if repo["full_name"] != REPOSITORY or repo["default_branch"] != "main":
        raise Skip("Unsupported repository or default branch")
    if "issue" not in event or "comment" not in event:
        raise Skip("A maintainer request is required")
    # A bare request reviews the current head at collection. A pinned
    # request additionally rejects pushes queued before collection.
    request = COMMAND.fullmatch(event["comment"]["body"].strip())
    if (
        "pull_request" not in event["issue"]
        or event["action"] != "created"
        or not request
        or event["comment"]["user"]["id"] != event["sender"]["id"]
    ):
        raise Skip("Expected /review with an optional full PR head SHA")
    number = event["issue"]["number"]
    requested_head = request[1]
    if type(number) is not int or number <= 0:
        raise ValueError("Invalid pull request number")

    roles = {}

    def role(user):
        if user["type"] != "User":
            return None
        login = user["login"]
        if not re.fullmatch(r"[a-zA-Z0-9-]+", login):
            return None
        if login not in roles:
            record = api.get(f"collaborators/{login}/permission")
            roles[login] = (record.get("user") or {}).get("id"), record.get("role_name")
        actor_id, name = roles[login]
        return name if actor_id == user["id"] else None

    # GitHub records the client App even when it acts as a user.
    # Check the attributed user and current role for each operation.
    if role(event["sender"]) not in MAINTAINERS:
        raise Skip("Only a maintainer may request a paid review", "authority")
    return number, requested_head, role


def authorize(api, event, *, progress=False):
    number, requested_head, role = requester(api, event)
    pr = ready_pr(api, number) if progress else current_pr(api, number)
    revision = Revision.from_pr(pr)
    if revision.repository_id != event["repository"]["id"]:
        raise Skip("Unexpected repository")
    if requested_head is not None and requested_head != revision.head:
        raise Skip("The event is stale", "head")
    return pr, revision, role


def review_context(api, event, bot):
    pr, revision, role = authorize(api, event)
    number = revision.number
    trusted = bool(
        (pr["head"].get("repo") or {}).get("id") == revision.repository_id
        and role(pr["user"]) in TRUSTED
    )

    reviews = api.pages(f"pulls/{number}/reviews")
    previous = {}
    prior_id = 0
    approved = False
    for review in sorted(reviews, key=lambda x: x["id"]):
        if (
            not review["user"]
            or review["user"]["type"] != "Bot"
            or review["user"]["login"] != bot
            or review["state"] not in {"COMMENTED", "APPROVED", "DISMISSED", "CHANGES_REQUESTED"}
        ):
            continue
        if review.get("commit_id") == revision.head and review["state"] != "COMMENTED":
            approved = review["state"] == "APPROVED"
        saved = history(review["body"] or "")
        if saved:
            previous = saved["state"]
            prior_id = review["id"]
            if saved["event"] == trigger_id(event):
                raise Skip("Review already delivered")

    discussion = []
    inline = api.pages(f"pulls/{number}/comments")
    questions = {}
    for note in inline:
        if (note["user"] or {}).get("type") == "Bot" and note["user"]["login"] == bot:
            match = re.search(
                r"<!-- decision-v1:([0-9a-f]{64}) -->$", note["body"].strip()
            )
            if match:
                questions[note["id"]] = match[1]
    notes = [
        ("issue", api.pages(f"issues/{number}/comments")),
        ("inline", inline),
        ("review", reviews),
    ]
    for kind, note in ((kind, row) for kind, group in notes for row in group):
        user = note["user"]
        if (
            not user
            or not note["body"]
            or (user["login"] == "github-actions[bot]" and user["type"] == "Bot"
                and note["body"].endswith("<!-- struct-review-status -->"))
            or note["body"].strip() == "/review"
            or COMMAND.fullmatch(note["body"].strip())
        ):
            continue
        # Confirming intent is separate from approving code. The author may
        # confirm a decision under the same role and identity checks as anyone else.
        # Association describes the relationship reported on the comment.
        # Use the authenticated account ID and current role for authorization.
        can_confirm = role(user) in MAINTAINERS
        body = note["body"]
        # Supply the original question alongside replies and the visible review
        # alongside its structured history. Strip only our machine-only trailer.
        if user["type"] == "Bot" and user["login"] == bot:
            body = MARKER.sub("", body.strip()).rstrip()
        discussion.append(
            {
                "id": note["id"],
                "author": user["login"],
                "body": body,
                "url": note.get("html_url", ""),
                "maintainer": can_confirm,
                "kind": kind,
                "in_reply_to_id": note.get("in_reply_to_id"),
                "decision_hash": questions.get(note.get("in_reply_to_id"), ""),
                "review_id": note.get("pull_request_review_id"),
                "commit_id": note.get("commit_id"),
                "created_at": note.get("created_at") or note.get("submitted_at"),
                "updated_at": note.get("updated_at") or note.get("submitted_at"),
            }
        )
    # IDs for issue comments, review replies and reviews are separate sequences.
    if len({n["id"] for n in discussion}) != len(discussion):
        raise ValueError("Ambiguous discussion IDs")
    threads, metadata = api.discussion(number)
    # A PR can be edited by someone other than its author. Cross-check
    # the body and editor against GitHub, never a name quoted in the text.
    maintainer_description = (
        bool(pr["body"])
        and metadata.get("body") == pr["body"]
        and "lastEditedAt" in metadata
        and (metadata["lastEditedAt"] is None and metadata.get("editor") is None
             or (metadata.get("editor") or {}).get("databaseId") == pr["user"]["id"])
        and role(pr["user"]) in MAINTAINERS
    )
    context = dict(
        repository=REPOSITORY,
        number=number,
        base_sha=revision.base,
        head_sha=revision.head,
        author=pr["user"]["login"],
        trusted=trusted,
        title=pr["title"],
        description=pr["body"] or "",
        maintainer_description=maintainer_description,
        changed_files=pr["changed_files"],
        previous=previous,
        comments=discussion,
        prior_review_id=prior_id,
        prior_approval=approved,
        threads=threads,
        checks=api.checks(revision.head),
    )
    latest = current_pr(api, number)
    revision.check_current(latest)
    return revision, context


def delivery_files(api, revision, metadata):
    """Use GitHub's hunks only for inline placement and approval validation."""
    # GitHub returns at most 3,000 files. Never anchor or approve against a subset.
    files = api.pages(f"pulls/{revision.number}/files") if metadata["changed_files"] <= 3000 else []
    if not files or len(files) != metadata["changed_files"]:
        return dict(metadata, files=[], incomplete=True, summary_only=True)
    return dict(metadata, files=files, incomplete=any(not f.get("patch") for f in files))
