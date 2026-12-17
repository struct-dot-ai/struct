"""Struct Review. Only the trusted base checkout runs in this process."""

import base64
import json
import os
import re
import sys
from pathlib import Path

from context import Skip, current_pr, delivery_files, digest, review_context, trigger_id
from findings import prepare
from rollout import missing_requirements
from source import moved_lines, verified_prose
from transport import GitHub, HTTPFailure, publish, read_metadata, read_result, write_inputs
from verdict import decision_hash, evaluate, md, prose_paths


MAX_INLINE = 40


def fingerprint(metadata, result=None):
    # Ordinary CI progress can change while the reviewer runs. It never grants approval.
    text = json.dumps(result)
    cited = [row for row in metadata["checks"] if row["url"] and row["url"] in text]
    return digest({**metadata, "checks": cited})


def verified_tests(result, metadata):
    """Check any cited test jobs against this commit and the affected component."""
    paths = tuple(path for change in metadata["files"]
                  for path in (change["filename"], change.get("previous_filename", "")))

    def affected(*roots):
        return any(path.startswith(roots) for path in paths)

    def relevant(name):
        if name == "cli":
            return affected("cli/", "contracts/cli/", "docs/", "crates/struct-api/")
        if name == "docs":
            return affected("docs/", "docs-tests/")
        if name == "rust" or name.startswith("stores / "):
            return affected("crates/", "contracts/sil/")
        if name == "parity / TypeScript and Python span parity":
            return affected("sdks/node/", "sdks/python/")
        if name == "sdk / node" or name.startswith(("sdk / node-tests (", "parity / Node ")):
            return affected("sdks/node/", "sdks/native/native/observation-wasm/")
        if name == "sdk / native-and-python" or name.startswith((
            "parity / Python SDK (", "parity / Compiled Python SDK (", "native / qualify (",
        )):
            return affected("sdks/python/", "sdks/native/native/", "sdks/native/scripts/",
                            "sdks/native/tests/") and not all(
                path.startswith("sdks/native/native/ruby-ext/") for path in paths if path
            )
        if name == "native / ruby-ext tests" or (
            name.startswith("native / verify (") and ", Ruby " in name
        ):
            return affected("sdks/native/ruby/", "sdks/native/native/ruby-ext/")
        return False

    jobs = {
        row["url"] for row in metadata["checks"]
        if row.get("url") and row.get("app_id") == 15368
        and row.get("conclusion") == "success"
        and relevant(row.get("name", ""))
    }
    # Pending CI is a merge constraint. Validate Actions citations when
    # supplied, without requiring a CI link for local checks or prose.
    for item in result["requirements"]:
        detail = item["tests"]["detail"]
        if item["tests"]["status"] == "pass" and (
            not re.search(r"\b(pass(?:ed|es)?|succeeded|verified)\b", detail, re.I)
            or re.search(r"\b(failed|failing|not|never|would|should|pending|unverified|"
                         r"expected to|might|maybe|planned|skipped|unknown|will|cannot)\b|n['’]t\b|\?", detail, re.I)
        ):
            return False
        for link in re.findall(r"https?://[^\s<>()]+", detail):
            if "/actions/" in link and link.rstrip(".,").split("#", 1)[0] not in jobs:
                return False
    return True


def payload(revision, current, metadata, result, event_id, *, policy=None, appendix=None):
    result = json.loads(json.dumps(result))
    anchors = {}
    for decision in result.get("decisions", []):
        anchors[decision["key"]] = (decision.pop("path", ""), decision.pop("line", 0))
    run_id = int(os.environ.get("GITHUB_RUN_ID", "0"))
    recommendation = evaluate(result, metadata, run_id=run_id)
    approve = False
    adverse = recommendation["verdict"] == "REQUEST_CHANGES"
    reason = ""
    if policy is not None and recommendation["verdict"] == "APPROVE":
        missing = missing_requirements(policy())
        if not verified_tests(result, metadata):
            reason = "Human review required. Check the reported test outcome and any cited jobs on this head."
        elif missing:
            reason = "Human review required. Missing branch protections — " + ", ".join(missing)
        else:
            approve = True
    body = recommendation["summary"]
    details = recommendation.get("details", "")
    # No workflow output or model text can supply arbitrary GitHub request fields.
    if metadata.get("summary_only"):
        revision.check_current(current)
        fields = {"commit_id": revision.head, "body": body, "comments": []}
        unplaced = []
        approve = False
    else:
        fields, unplaced = prepare(
            revision, current, metadata["files"],
            {"summary": body, "findings": recommendation["findings"]},
        )
    # Findings and questions share one budget. Keep the full verdict and history.
    comments = fields["comments"]
    if len(comments) > MAX_INLINE:
        unplaced.extend(comments[MAX_INLINE:])
        del comments[MAX_INLINE:]
        approve = False
        reason = "Human review required. Additional findings exceed the inline limit."
    prior = {d["key"]: d for d in metadata["previous"].get("decisions", [])}
    # A new decision gets one question in a resolvable inline discussion.
    # When the anchor is unavailable, keep the question in the summary instead.
    for decision in recommendation["state"].get("decisions", []):
        if decision.get("reply_hash"):
            continue
        old = prior.get(decision["key"])
        if (
            old
            and not old.get("reply_hash")
            and all(old[k] == decision[k] for k in ("title", "before", "after"))
        ):
            continue
        path, line = anchors.get(decision["key"], ("", 0))
        if (
            type(line) != int
            or line < 1
            or path not in {f["filename"] for f in metadata["files"]}
        ):
            continue
        label = decision["id"]
        question = next(
            (s for s in (details or body).splitlines() if f"**{label}** · Should " in s), ""
        )
        if question and len(comments) == MAX_INLINE:
            located = f"{question} · {md(path)} L{line}"
            body = body.replace(question, located, 1)
            details = details.replace(question, located, 1)
        elif question:
            inline, _ = prepare(
                revision,
                current,
                metadata["files"],
                {
                    "summary": "Decision",
                    "findings": [
                        {
                            "path": path,
                            "start_line": line,
                            "line": line,
                            "body": question.removeprefix("- "),
                        }
                    ],
                },
            )
            if inline["comments"]:
                inline["comments"][0]["body"] += (
                    f"\n\n<!-- decision-v1:{decision_hash(decision)} -->"
                )
                comments.extend(inline["comments"])
                body = body.replace(question, "", 1)
    notes = []
    for f in unplaced:
        start, end = f.get("start_line", f["line"]), f["line"]
        span = str(end) if start == end else f"{start}–{end}"
        notes.append(f"- {md(f['path'])} L{span} — {f['body']}")
    saved = {
        "event": event_id,
        "base": revision.base,
        "head": revision.head,
        "state": recommendation["state"],
    }
    marker = base64.urlsafe_b64encode(
        json.dumps(saved, separators=(",", ":")).encode()
    ).decode()
    summary, separator, verification = body.partition("<details>")
    if notes:
        extra = "\n\n### Additional findings\n\n" + "\n".join(notes)
        if details:
            details += extra
        else:
            summary = summary.rstrip() + extra
    if separator:
        verification = separator + verification
        if reason:
            verification = verification.removesuffix("</details>") + reason + "\n\n</details>"
    body = "\n\n".join(filter(None, (summary.rstrip(), verification)))
    # Placement can add notes and locations after the verification table was sized.
    if len(body.encode()) > 32_000:
        details = details or body
        body = "Human review required. See the full report for findings and verification."
        approve = False
    if details:
        if run_id <= 0 or appendix is None:
            raise ValueError("Missing destination for review overflow")
        url = f"https://github.com/{metadata['repository']}/actions/runs/{run_id}"
        body += f"\n\n[Full review details in the Actions run summary]({url})"
        appendix.append(f"## Review findings for PR #{revision.number} at `{revision.head}`\n\n"
                        + details + "\n")
    fields["body"] = f"{body}\n\n<!-- struct-review-v1:{marker} -->"
    if len(fields["body"].encode()) > 64_000:
        raise ValueError("Review exceeds the single-summary limit")
    return (fields, approve, adverse) if policy is not None else fields


def deliver(api, event, bot, bundle, send=publish, *, approvals=False, receipt=None):
    revision, metadata = review_context(api, event, bot)
    if fingerprint(metadata, bundle["result"]) != bundle["fingerprint"]:
        raise Skip("Review inputs changed before delivery")
    metadata = delivery_files(api, revision, metadata)
    files = metadata["files"]
    moves = [f for f in files if "previous_filename" in f]
    if moves or sum(f["additions"] + f["deletions"] for f in files) > 1000:
        candidates = [f for f in files if prose_paths(f)]
        if candidates:
            metadata["prose_files"] = verified_prose(Path.cwd(), revision.base, revision.head, candidates)
        moves = [f for f in moves if f["filename"] not in metadata.get("prose_files", ())]
        if moves:
            metadata["moved_lines"] = moved_lines(Path.cwd(), revision.base, revision.head, moves)
    current = current_pr(api, revision.number)
    args = (revision, current, metadata, bundle["result"], trigger_id(event))
    appendix = []
    if approvals:
        fields, approve, adverse = payload(
            *args, policy=lambda: api.get("rules/branches/main"), appendix=appendix
        )
    else:
        fields, approve, adverse = payload(*args, appendix=appendix), False, False
    # Pagination and rule checks can outlive a confirmation or cited check.
    final_revision, latest = review_context(api, event, bot)
    if final_revision != revision or fingerprint(latest, bundle["result"]) != bundle["fingerprint"]:
        raise Skip("Review inputs changed before submission")
    revision.check_current(current_pr(api, revision.number))
    if appendix:
        details = "".join(appendix)
        if len(details.encode()) > 1024 * 1024:
            raise ValueError("Review details exceed the Actions step summary limit")
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            output.write(details)
    if approve:
        expected = "APPROVED"
        response = send(revision.number, fields, approve=True)
    elif adverse and metadata.get("prior_approval"):
        # A comment alone leaves a previous approval on this commit effective.
        expected = "CHANGES_REQUESTED"
        response = send(revision.number, fields, supersede=True)
    else:
        expected = "COMMENTED"
        response = send(revision.number, fields)
    if response["commit_id"] != revision.head or response["state"] != expected:
        raise ValueError("Unexpected review receipt")
    try:
        latest = current_pr(api, revision.number)
    except Skip as exc:
        raise Skip(f"Feedback was delivered. {exc}") from exc
    if revision != type(revision).from_pr(latest):
        raise Skip(
            "Feedback was delivered on a superseded commit. Review the new head."
        )
    if receipt is not None:
        receipt(expected)
    return response["id"]


def main(stage):
    env = os.environ
    if env["STRUCT_REVIEW_MODE"] not in {"feedback", "approve"} or env["GITHUB_EVENT_NAME"] != "issue_comment":
        raise Skip("Review is disabled")
    if env["GITHUB_RUN_ATTEMPT"] != "1":
        raise Skip("Use a new maintainer /review comment to retry")
    if not re.fullmatch(r"[a-z0-9-]+", env["APP_SLUG"]):
        raise ValueError("Expected the installed App slug")
    bot = env["APP_SLUG"] + "[bot]"
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text())
    if "issue" not in event or "comment" not in event:
        raise ValueError("Mismatched event")
    api = GitHub(env["GITHUB_SHA"], env["GITHUB_RUN_ID"], env.get("GH_TOKEN", ""))
    directory = Path(env["RUNNER_TEMP"])
    result_file = directory / "review.json"
    if stage == "collect":
        _, metadata = review_context(api, event, bot)
        if env.get("REVIEW_HEAD", metadata["head_sha"]) != metadata["head_sha"]:
            raise Skip("The PR changed since authorization")
        write_inputs(metadata, directory)
        with open(env["GITHUB_OUTPUT"], "a") as output:
            print("eligible=true", file=output)
    elif stage == "validate":
        metadata = read_metadata(directory)
        result = read_result(directory / "codex-output.json", metadata)
        result_file.write_text(
            json.dumps({"fingerprint": fingerprint(metadata, result), "result": result})
        )
    elif stage == "deliver":
        if env["ISSUED_APP_SLUG"] != env["APP_SLUG"]:
            raise ValueError("Unexpected App identity")
        def record(state):
            with open(env["GITHUB_OUTPUT"], "a") as output:
                print(f"review_state={state}", file=output)

        review_id = deliver(
            api, event, bot, json.loads(result_file.read_text()),
            approvals=env["STRUCT_REVIEW_MODE"] == "approve", receipt=record,
        )
        print(f"Delivered review {int(review_id)}")
    else:
        raise ValueError("Unknown stage")


def entrypoint(stage):
    try:
        main(stage)
    except Skip as skipped:
        print(skipped)
    except HTTPFailure as failure:
        print(
            f"Review could not complete (HTTP {failure.status}). Human review required.",
            file=sys.stderr,
        )
        sys.exit(1)
    except Exception as failure:  # noqa: BLE001 -- do not log request or model data
        # Avoid putting model content, PR text or service response bodies in Actions logs.
        print(
            f"Review could not complete ({type(failure).__name__}). Human review required.",
            file=sys.stderr,
        )
        sys.exit(1)


if __name__ == "__main__":
    entrypoint(sys.argv[1])
