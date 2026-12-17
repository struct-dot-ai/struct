"""Build a read-only review packet using the trusted base tree and GitHub metadata."""

import base64
import hashlib
import json
import re
from pathlib import Path, PurePosixPath

from findings import Revision, SHA
from mapper import map_changes, named_evidence

ROOT = Path(__file__).resolve().parents[2]
REPOSITORY = "struct-dot-ai/struct"
MAINTAINERS = {"admin", "maintain"}
TRUSTED = MAINTAINERS | {"write"}
MARKER = re.compile(r"<!-- struct-review-v1:([A-Za-z0-9_-]+=*) -->$")
MAX_BYTES = 320_000
COMMAND = re.compile(rf"/review(?: ({SHA.pattern}))?")


class Skip(Exception):
    """A legitimate event for which no paid review is needed."""


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def history(body):
    match = MARKER.search(body.strip())
    return json.loads(base64.urlsafe_b64decode(match[1])) if match else None


def trigger_id(event):
    return f"command-{event['repository']['id']}-{event['issue']['number']}-{int(event['comment']['id'])}"


def visible_file(root, path, limit=60_000):
    parts = PurePosixPath(path)
    if parts.is_absolute() or ".." in parts.parts:
        raise ValueError("Invalid path")
    file = root / parts
    if any(p.is_symlink() for p in (file, *file.parents) if p.is_relative_to(root)):
        return None
    if not file.is_file() or file.stat().st_size > limit:
        return None
    data = file.read_bytes()
    if b"\0" in data:
        return None
    return data.decode(errors="replace")


def excerpt(content, locations, names, limit):
    """Return small, labelled ranges rather than presenting a partial file as complete."""
    lines = content.splitlines()
    windows = []
    for line in locations:
        windows.append((max(0, line - 10), line + 12))
    for name in dict.fromkeys(names):
        if len(windows) >= 10:
            break
        index = next((i for i, text in enumerate(lines) if name in text), None)
        if index is not None:
            windows.append((index, index + 22))
    result = ""
    for first, end in windows:
        if first >= len(lines) or len(result) + 100 >= limit:
            break
        block = f"\n[base excerpt starting at L{first + 1}]\n" + "\n".join(
            lines[first:end]
        )
        result += block[: max(360, limit // max(len(windows), 1))]
    return result[:limit]


def references(root, files):
    paths = sorted(
        {f[k] for f in files for k in ("filename", "previous_filename") if k in f}
    )
    mapping = map_changes(root, paths)
    pages = sorted({p for values in mapping.values() for p in values})
    evidence = {}
    cited = {}
    for page in pages:
        source = visible_file(root, page)
        if source is None:
            raise ValueError("Missing or oversized mapped documentation")
        evidence[page] = source
        for section in source.split("\n## "):
            for link, symbol in re.findall(r"\]\(([^)#\s]+)(?:#([^)]*))?\)", section):
                if ":" in link:
                    continue
                target = (root / page).parent.joinpath(link).resolve()
                if target.is_relative_to(root):
                    keys = cited.setdefault(str(target.relative_to(root)), [])
                    if symbol:
                        keys.append(symbol)
                    for _, names in named_evidence(section.splitlines()):
                        keys.extend(names)
    changes = {}
    for file in files:
        path = file.get("previous_filename", file["filename"])
        changes[path] = [
            int(n)
            for n in re.findall(r"^@@ -(\d+)", file.get("patch") or "", re.MULTILINE)
        ]
    budget = 160_000 - len(json.dumps(evidence))
    omitted, excerpts = [], {}
    ordered = sorted(cited, key=lambda name: not bool(cited[name]))
    for path in dict.fromkeys(paths + ordered):
        if path in evidence:
            continue
        if budget < 150:
            omitted.append(path)
            continue
        # Prefer changed files, but leave room for relevant assertions from large test suites.
        content = visible_file(root, path, limit=2_000_000)
        if content is None:
            if (root / path).is_file():
                omitted.append(path)
            continue
        limit = min(budget, 32_000 if path in changes else 6_000)
        if len(json.dumps(content)) <= limit:
            evidence[path] = content
            budget -= len(json.dumps(content))
        else:
            omitted.append(path)
            part = excerpt(
                content, changes.get(path, []), cited.get(path, []), min(6_000, limit)
            )
            if part:
                excerpts[path] = part
                budget -= len(json.dumps(part))
    return {
        "mapped_pages": mapping,
        "base_content": evidence,
        "base_excerpts": excerpts,
        "omitted_files": omitted,
    }


def _trim_optional(context, limit):
    """Keep the longest fitting prefix of optional references, changed paths first."""
    content = context["base_content"]
    excerpts = context["base_excerpts"]
    mapping = context["mapped_pages"]
    pages = {page for matches in mapping.values() for page in matches}
    paths = dict.fromkeys([*mapping, *excerpts, *content])
    optional = [
        path for path in paths
        if path not in pages and (path in content or path in excerpts)
    ]

    def candidate(keep):
        drop = set(optional[keep:])
        # Excerpt paths are already marked as omitted by references().
        omitted = [path for path in optional[keep:] if path in content]
        return {
            **context,
            "base_content": {p: v for p, v in content.items() if p not in drop},
            "base_excerpts": {p: v for p, v in excerpts.items() if p not in drop},
            "omitted_files": context["omitted_files"] + omitted,
        }

    # Include JSON escaping and omission markers without serializing once per file.
    low, high = 0, len(optional)
    while low < high:
        keep = (low + high + 1) // 2
        if len(json.dumps(candidate(keep))) <= limit:
            low = keep
        else:
            high = keep - 1
    return candidate(low)


def current_pr(api, number):
    """Bind the PR diff to the workflow checkout even when GitHub caches base.sha."""
    def ready():
        pr = api.get(f"pulls/{number}")
        if (
            pr["base"]["ref"] != "main"
            or pr["number"] != number
            or pr["draft"]
            or pr["state"] != "open"
        ):
            raise Skip("Not an open, ready PR to main")
        return pr

    def live_main():
        current = api.get("git/ref/heads/main")["object"]["sha"]
        if current != api.base or not SHA.fullmatch(current):
            raise Skip("Main changed. Request another review on the current base.")
        return current

    pr = ready()
    revision = Revision.from_pr(pr)
    current = live_main()
    if revision.base == current:
        return pr
    # The PR file list is a three-dot comparison. Only use it with newer policy
    # and docs if both comparisons still start at the same commit.
    def merge_base(base):
        result = api.get(f"compare/{base}...{revision.head}?per_page=1")
        commit = result["merge_base_commit"]["sha"]
        if not SHA.fullmatch(commit):
            raise ValueError("Invalid comparison merge base")
        return commit

    if merge_base(revision.base) != merge_base(current):
        raise Skip("The PR diff changed. Update the branch and request another review.")
    # A comparison can take longer than the final readiness check.
    pr = ready()
    if revision != Revision.from_pr(pr):
        raise Skip("The PR changed during comparison")
    live_main()
    return {**pr, "base": {**pr["base"], "sha": current}}


def review_context(api, event, bot, *, root=ROOT):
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
    pr = current_pr(api, number)
    revision = Revision.from_pr(pr)
    if revision.repository_id != repo["id"]:
        raise Skip("Unexpected repository")
    if requested_head is not None and requested_head != revision.head:
        raise Skip("The event is stale")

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

    # GitHub records the client App even for a comment sent as a user.
    # Authorize the matching user by current role. This grants no authority
    # to supply human decision confirmations through the same client.
    if role(event["sender"]) not in MAINTAINERS:
        raise Skip("Only a maintainer may request a paid review")
    trusted = bool(
        (pr["head"].get("repo") or {}).get("id") == repo["id"]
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
            or user["login"] == bot
            or not note["body"]
            or note["body"].strip() == "/review"
            or COMMAND.fullmatch(note["body"].strip())
        ):
            continue
        # Confirming intent is separate from approving code. The author may
        # confirm a decision under the same role and identity checks as anyone else.
        can_confirm = (
            user["type"] == "User"
            and not note.get("performed_via_github_app")
            and note.get("author_association") in {"MEMBER", "OWNER", "COLLABORATOR"}
            and role(user) in MAINTAINERS
        )
        discussion.append(
            {
                "id": note["id"],
                "author": user["login"],
                "body": note["body"],
                "url": note["html_url"],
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
        and not pr.get("performed_via_github_app")
        and role(pr["user"]) in MAINTAINERS
    )
    files = api.pages(f"pulls/{number}/files")
    if not files or len(files) != pr["changed_files"]:
        raise ValueError("Incomplete GitHub file list")
    # GitHub's PR files endpoint returns a three-dot comparison with the merge base.
    if len(json.dumps(files)) > MAX_BYTES:
        raise ValueError("Diff exceeds the static review budget. Require human review.")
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
        files=[
            {
                k: f[k]
                for k in (
                    "filename",
                    "previous_filename",
                    "status",
                    "additions",
                    "deletions",
                    "patch",
                )
                if k in f
            }
            for f in files
        ],
        previous=previous,
        comments=discussion,
        prior_review_id=prior_id,
        prior_approval=approved,
        threads=threads,
        checks=api.checks(revision.head),
        incomplete=any(not f.get("patch") for f in files),
        **references(root, files),
    )
    # Uncited checks can finish between collection and delivery. Size optional
    # references for the longest GitHub conclusion, keeping the actual checks
    # in the packet and applying the hard cap to the real required payload.
    reserve = sum(
        max(0, len('"action_required"') - len(json.dumps(check["conclusion"])))
        for check in context["checks"]
    )
    if len(json.dumps(context)) + reserve > MAX_BYTES:
        context = _trim_optional(context, MAX_BYTES - reserve)
        if len(json.dumps(context)) > MAX_BYTES:
            raise ValueError(
                "Review context exceeds the static review budget. Require human review."
            )
    latest = current_pr(api, number)
    revision.check_current(latest)
    return revision, context
