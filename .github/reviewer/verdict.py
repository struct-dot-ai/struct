"""Offline review policy. The caller supplies a trusted snapshot and checks it again before posting."""

import hashlib
import html
import json
import re
import unicodedata
from datetime import datetime, timedelta
from decimal import Decimal
from pathlib import Path

SCHEMA = json.loads(Path(__file__).with_name("schema.json").read_text(encoding="utf-8"))
DEFS = SCHEMA["$defs"]
LEVELS = {"INFO": "ℹ️ **INFO**", "WARNING": "⚠️ **WARNING**", "ERROR": "❌ **ERROR**"}
CELLS = ("product", "architecture", "code", "tests", "live")
KINDS = {"product": "P", "architecture": "A"}
PRODUCT = {"new", "changed", "removed"}
LOGIN = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9-]{0,38}")
REPO = re.compile(r"[a-zA-Z0-9-]+/[a-zA-Z0-9_-][a-zA-Z0-9_.-]*")
COMMENT = re.compile(r"(issuecomment-|discussion_r|pullrequestreview-)([1-9][0-9]*)")
STREAMS = {"issuecomment-": "issue", "discussion_r": "inline", "pullrequestreview-": "review"}
STEP = re.compile(r"actions/runs/[1-9][0-9]*/(?:attempts/[1-9][0-9]*/)?job/[1-9][0-9]*#step:[0-9]+:[0-9]+")
URL = re.compile(r"https?://[^\s<>()]+", re.IGNORECASE)


def require(ok):
    if not ok:
        raise ValueError("Invalid review data")


def plain(value):
    require(type(value) is str)
    require(not any(unicodedata.category(c) in {"Cc", "Cf", "Cs"} and c not in "\n\r\t" for c in value))
    require("<!--" not in value and "-->" not in value)


def validate(value, spec):
    """Check the closed subset of JSON Schema used by the model contract."""
    if "$ref" in spec:
        spec = DEFS[spec["$ref"].split("/")[-1]]
    kind = spec["type"]
    require(
        type(value) is {"string": str, "integer": int, "boolean": bool, "array": list, "object": dict}[kind]
    )
    if kind == "object":
        require(value.keys() == spec["properties"].keys())
        for key, rule in spec["properties"].items():
            validate(value[key], rule)
    elif kind == "array":
        require(spec["minItems"] <= len(value) <= spec["maxItems"])
        for item in value:
            validate(item, spec["items"])
    elif kind == "integer":
        require(spec["minimum"] <= value <= spec["maximum"])
    elif kind == "string":
        require(len(value) <= spec.get("maxLength", 1300))
        plain(value)
        require(len(value.strip()) >= spec.get("minLength", 0))
        require("enum" not in spec or value in spec["enum"])
        require("pattern" not in spec or re.fullmatch(spec["pattern"], value))


def md(text):
    """Model prose is text, never raw Markdown, HTML, mentions or review markers."""
    text = html.escape(" ".join(text.split()), quote=False)
    text = re.sub(r"([\\`*_\[\]~])", r"\\\1", text)
    return text.replace("|", "&#124;").replace("@", "&#64;").replace("://", "&#58;//")


def evidence(text, repo):
    # Only construct clickable URLs inside this repository.
    def link(match):
        url = match[0]
        suffix = url.removeprefix(f"https://github.com/{repo}/")
        if ".." not in suffix and (
            STEP.fullmatch(suffix)
            or re.fullmatch(r"(blob|tree|commit|actions/runs|issues|pull)/[A-Za-z0-9_./#-]+", suffix)
        ):
            return f"[source]({url})"
        return "[unverified link omitted]"

    pieces = []
    start = 0
    for match in URL.finditer(text):
        pieces.extend([md(text[start : match.start()]), link(match)])
        start = match.end()
    return " ".join(p for p in [*pieces, md(text[start:])] if p)


def path_ok(path):
    plain(path)
    require(len(path) <= 512 and "\\" not in path and not set(path.split("/")) & {"", ".", ".."})
    require(not any(c in path for c in "\r\n\t"))


def complete_patch(patch, counts):
    # Count both sides of each hunk. A truncated context line can leave + and - totals intact.
    old = new = additions = deletions = 0
    for line in patch.rstrip("\n").split("\n"):
        header = re.fullmatch(r"@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@.*", line)
        if header:
            if old or new:
                return False
            old, new = int(header[1] or 1), int(header[2] or 1)
        elif line == r"\ No newline at end of file":
            continue
        elif line and line[0] in " +-":
            old -= line[0] != "+"
            new -= line[0] != "-"
            additions += line[0] == "+"
            deletions += line[0] == "-"
            if min(old, new) < 0:
                return False
        else:
            return False
    return old == new == 0 and (additions, deletions) == counts and sum(counts) > 0


PROSE = (".md", ".mdx", ".rst", ".txt")


def documentation_tree(path):
    return "docs" in path.split("/")[:-1] or path.startswith(
        ("external-docs/", "engineering/product/", "engineering/architecture/")
    )


def prose_paths(file):
    return all(path.startswith("docs/") and path.lower().endswith(PROSE)
               for path in (file["filename"], file.get("previous_filename", file["filename"])))


def eligibility(c, result):
    reasons = []
    if not c["trusted"]:
        reasons.append("independent contributor review")
    for key in ("draft", "incomplete"):
        require(type(c.get(key, False)) is bool)
        if c.get(key):
            reasons.append(key + " pull request snapshot")
    if any(r["change"] == "unclear" for r in result["requirements"]):
        reasons.append("unclear intent")

    files = c["files"]
    require(type(files) is list and files)
    if len(files) >= 3000 or c.get("changed_files", len(files)) != len(files):
        reasons.append("possibly incomplete file list")
    names = set()
    lines = 0
    for file in files:
        name = file["filename"]
        path_ok(name)
        require(name not in names)
        names.add(name)
        if file.get("status") not in {"added", "removed", "modified", "renamed", "copied"}:
            reasons.append("unknown file status")
        if "previous_filename" in file or file.get("status") in {"renamed", "copied"}:
            path_ok(file["previous_filename"])
        counts = file["additions"], file["deletions"]
        require(all(type(n) is int and n >= 0 for n in counts))
        patch = file.get("patch") or ""
        require(type(patch) is str)
        if not complete_patch(patch, counts) or file.get("changes", sum(counts)) != sum(counts):
            reasons.append("missing or incomplete diff")
        # Only verified prose is exempt. Count a rename or copy once if
        # either path or either Git object fails to qualify.
        if not prose_paths(file) or name not in c.get("prose_files", ()):
            charge = sum(counts)
            if "previous_filename" in file:
                footprint = c.get("moved_lines", {}).get(name)
                if type(footprint) is not int or footprint < 0:
                    reasons.append("unverified moved file size")
                else:
                    charge = max(charge, footprint)
            lines += charge
    if lines > 1000:
        reasons.append(f"{lines:,} changed lines exceed the 1,000-line limit")
    return names, list(dict.fromkeys(reasons))


def index(items):
    by_key = {item["key"]: item for item in items}
    require(len(by_key) == len(items))
    return by_key


def validate_context(c):
    require(type(c) is dict and REPO.fullmatch(c["repository"]) and LOGIN.fullmatch(c["author"]))
    require(type(c["number"]) is int and c["number"] > 0 and type(c["trusted"]) is bool)
    for key in ("base_sha", "head_sha"):
        validate(c[key], DEFS["sha"])
        require(c.get("current_" + key, c[key]) == c[key])
    require(type(c["description"]) is str and type(c["checks"]) is list and type(c["threads"]) is list)
    require(c["base_sha"] != c["head_sha"] and type(c["comments"]) is list)


def watermarks(data):
    require(type(data) is dict)
    for stream, number in data.items():
        require(stream in STREAMS)
        require(type(number) is int and number > 0)


class HistoryOverflow(ValueError):
    """Validated review history exceeds the marker budget."""


def history(c):
    """State comes only from a prior trusted review of this PR, never the model."""
    old = c["previous"]
    require(type(old) is dict)
    if not old:
        return {}
    require(
        old.keys()
        == {
            "repository",
            "number",
            "head_sha",
            "base_sha",
            "decisions",
            "requirements",
            "findings",
            "issued",
            "seen",
        }
    )
    require(
        old["repository"] == c["repository"] and type(old["number"]) is int and old["number"] == c["number"]
    )
    require(type(old["requirements"]) is list and len(old["requirements"]) <= 30)
    # A first partial pass can establish blockers, never verified requirements.
    if not old["requirements"]:
        require(not old["decisions"] and any(f["severity"] != "INFO" for f in old["findings"]))
    require(type(old["decisions"]) is list and len(old["decisions"]) <= 20)
    for key in ("base_sha", "head_sha"):
        validate(old[key], DEFS["sha"])
    watermarks(old["seen"])
    require(old["issued"].keys() == {"P", "A"})
    require(all(type(n) is int and 0 <= n < 10**7 for n in old["issued"].values()))
    require(type(old["findings"]) is list)
    overflow = [f for f in old["findings"] if f["key"].startswith("review-overflow-")]
    validate(old["findings"], dict(SCHEMA["properties"]["findings"], maxItems=50 + bool(overflow)))
    ids = set()
    for d in old["decisions"]:
        validate(
            {k: d[k] for k in DEFS["decision"]["required"] if k != "confirmation_quote"}
            | {"confirmation_quote": ""},
            DEFS["decision"],
        )
        require(
            d.keys() == (set(DEFS["decision"]["required"]) - {"confirmation_quote"}) | {"id", "reply_hash"}
        )
        prefix = KINDS[d["kind"]]
        require(
            re.fullmatch(prefix + r"[1-9][0-9]*", d["id"]) and int(d["id"][1:]) <= old["issued"][prefix]
        )
        require(d["id"] not in ids)
        ids.add(d["id"])
        require(re.fullmatch("[a-f0-9]{64}" if d["confirmation_comment_id"] else "(?:description:[a-f0-9]{64})?", d["reply_hash"]))
    for row in old["requirements"]:
        require(row.keys() == {"key", "title", "change", "gaps"})
        for field in ("key", "title", "change"):
            validate(row[field], DEFS["requirement"]["properties"][field])
        require(type(row["gaps"]) is list and set(row["gaps"]) <= set(CELLS))
    index(old["decisions"] + old["requirements"] + old["findings"])
    if len(json.dumps(old)) > (21500 if overflow else 21000):
        raise HistoryOverflow
    return old


def replies(c, old):
    """Issue, review and inline replies use independent GitHub ID sequences."""
    prefix = f"https://github.com/{c['repository']}/pull/{c['number']}#"
    seen = dict(old.get("seen", {}))
    comments = {}
    ids = set()
    for comment in c["comments"]:
        number = comment["id"]
        require(type(number) is int and number > 0 and number not in ids)
        ids.add(number)
        url = comment["url"]
        match = COMMENT.fullmatch(url.removeprefix(prefix)) if url.startswith(prefix) else None
        if not match or str(number) != match[2]:
            continue
        stream = match[1]
        seen[stream] = max(seen.get(stream, 0), number)
        author = comment["author"].casefold()
        if (
            comment["maintainer"] is True
            and LOGIN.fullmatch(author)
            and not author.endswith("bot")
            and author not in {"codex", "copilot", "dependabot", "github-actions"}
        ):
            require(type(comment["body"]) is str)
            comments[number] = (stream, comment)
    return seen, comments


AFFIRM = r"(?:yes|(?:i )?(?:confirm(?:ed)?|approv(?:e|ed)|agree(?:d)?(?: with)?|support))"
# Equivalences are deliberately narrow. Unknown words in a reply count against it.
WORDS = {
    word: str(i)
    for i, word in enumerate(
        ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"]
    )
}
WORDS.update(
    {
        "seconds": "second",
        "sec": "second",
        "secs": "second",
        "s": "second",
        "milliseconds": "ms",
        "preserve": "keep",
        "retain": "keep",
        "keeps": "keep",
        "allows": "allow",
        "enable": "allow",
        "supports": "allow",
        "support": "allow",
        "configurable": "override",
        "overrides": "override",
        "custom": "override",
    }
)
FILLER = {
    "a",
    "an",
    "the",
    "to",
    "and",
    "of",
    "for",
    "is",
    "as",
    "at",
    "be",
    "in",
    "with",
    "by",
    "it",
    "its",
    "this",
    "we",
    "should",
}
UNCERTAIN = re.compile(
    r"\b(?:no|not|never|without|except|unless|but|however|if|or|only|until|pending|"
    r"maybe|perhaps|provided|assuming|instead|also|actually|reject|disagree|disable|"
    r"remove|drop|stop|withdraw|retract|revoke|rescind|changed my mind|take (?:that|it) back|wait|unsure|unclear|think|might|"
    r"probably|prefer|cannot|hold|reconsider|wrong|don.t|can.t|won.t|isn.t)\b",
    re.IGNORECASE,
)


def terms(text):
    text = re.sub(r"(\d)(ms|s|sec|seconds?)\b", r"\1 \2", text.casefold())
    return {WORDS.get(w, w) for w in re.findall(r"[a-z]+|[0-9]+", text) if w not in FILLER}


def matches_proposal(phrase, item):
    """Accept a single affirmative restatement, never an unrelated second request."""
    if (
        not re.fullmatch(r"[A-Za-z0-9 -]+", phrase)
        or UNCERTAIN.search(phrase)
        or re.search(r"(^| )-\d", phrase)
    ):
        return False
    if UNCERTAIN.search(item["after"]):
        return False
    proposed = terms(item["after"])
    subject = proposed | terms(item["title"])
    answer = terms(phrase)
    clauses = phrase.casefold().split(" and ")
    if len(clauses) > 2 or any(not (terms(clause) & proposed) for clause in clauses):
        return False
    # A duration, target or other concrete value must survive paraphrasing.
    if {w for w in proposed if w.isdigit()} != {w for w in answer if w.isdigit()}:
        return False
    if ("override" in proposed) != ("override" in answer):
        return False
    overlap = proposed & answer
    return (
        len(overlap) >= 3
        and len(overlap) * 3 >= len(proposed) * 2
        and answer <= subject | {"keep", "allow"}
    )


WITHDRAWAL = re.compile(
    r"\b(withdraw|retract|revoke|rescind|do not confirm|hold off|changed my mind|"
    r"take (?:it|that) back|no longer|actually|disagree|reject|reconsider|"
    r"hold|stop|cancel|wait|(?:do not|don['’]t) proceed)\b",
    re.I,
)


def confirms_proposal(phrase, item, choices, *, paraphrase=False):
    statement = phrase.strip().rstrip(".!")
    exact = [d["key"] for d in choices if d["after"].strip().rstrip(".!") == statement]
    if exact:
        return (
            exact == [item["key"]]
            and len(terms(statement)) >= 3
            and not WITHDRAWAL.search(statement)
        )
    return paraphrase and [
        d["key"] for d in choices if matches_proposal(phrase, d)
    ] == [item["key"]]


def explicit(body, label, item, known, choices):
    phrase = body.strip().removesuffix(".").removesuffix("!").strip()
    if not phrase or any(ch in phrase for ch in "\r\n?"):
        return False
    if known and re.fullmatch(
        rf"(?:{AFFIRM}[,: ]+{label}|{label}[,: ]+(?:is )?{AFFIRM})", phrase, re.IGNORECASE
    ):
        return True
    match = re.fullmatch(rf"{AFFIRM}[,: ]+(?:that )?(.+)", phrase, re.IGNORECASE)
    if not match:
        return False
    return confirms_proposal(match[1], item, choices, paraphrase=known)


def decision_hash(item):
    fields = [item[key] for key in ("key", "kind", "title", "before", "after")]
    return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()


def timestamp(value):
    if type(value) is not str or "T" not in value:
        return None
    try:
        time = datetime.fromisoformat(value)
    except ValueError:
        return None
    return time if time.utcoffset() == timedelta(0) else None


def associated(stream, note, item):
    kind = STREAMS[stream]
    if note.get("kind", kind) != kind:
        return False
    created = timestamp(note.get("created_at"))
    updated = timestamp(note.get("updated_at"))
    if note.get("created_at") and not created:
        return False
    if note.get("updated_at") and (not updated or updated != created):
        return False  # Ask for a fresh reply instead of interpreting an edit.
    parent = note.get("in_reply_to_id")
    if kind == "inline":
        return type(parent) is int and parent > 0 and note.get("decision_hash") == decision_hash(item)
    return parent is None and not note.get("decision_hash")


def earlier(note, channel, reply, stream):
    # Compare the conflict's last edit to the affirmative reply's creation.
    # IDs from different APIs cannot establish chronology.
    start = timestamp(reply.get("created_at"))
    created = timestamp(note.get("created_at"))
    updated = timestamp(note.get("updated_at"))
    if note.get("updated_at") and (not updated or (created and updated < created)):
        return False
    end = updated or created
    if start and end:
        return end < start
    return channel == stream and not note.get("updated_at") and note["id"] < reply["id"]


def withdrawn(comments, stream, reply, label, item, choices):
    # A later comment can link an earlier decision and confirm other rules.
    # Ignore uncertainty words inside exact, distinct proposals only. Keep
    # surrounding text, including any actual withdrawal, in the check.
    def unrelated(match):
        other, statement = match.groups()
        if other == label or re.search(r"\b" + label + r"\b", statement, re.I):
            return match[0]
        keys = [d["key"] for d in choices if d["after"].strip().rstrip(".!") == statement.strip().rstrip(".!")]
        if len(keys) != 1 or keys[0] == item["key"] or WITHDRAWAL.search(statement):
            return match[0]
        return ""
    topic = terms(item["title"] + " " + item["after"]) - {"allow", "keep"}
    for channel, note in comments.values():
        body = note["body"]
        if note["id"] == reply["id"] or earlier(note, channel, reply, stream):
            continue
        if not UNCERTAIN.search(body):
            continue
        body = re.sub(
            r"(?m)^\*\*([PA][1-9][0-9]*)\*\*[ \t]*\n(?:[ \t]*\n)*I confirm ([^\n]+)$",
            unrelated, body.replace("\r\n", "\n"),
        )
        if not UNCERTAIN.search(body):
            continue
        labels = set(re.findall(r"\b[PA][1-9][0-9]*\b", body.upper()))
        if labels:
            if label in labels:
                return True
            continue
        if note.get("decision_hash"):
            if note["decision_hash"] == decision_hash(item):
                return True
            continue
        if len(terms(body) & topic) >= 2:
            return True
        if note["author"].casefold() == reply["author"].casefold() and re.search(
            r"\b(?:withdraw|retract|revoke|rescind|no longer (?:agree|approve|confirm)|"
            r"changed my mind|hold off|take (?:that|it) back|(?:do not|don't) proceed)\b|"
            r"^(?:actually,? )?no[.! ]*$",
            body,
            re.IGNORECASE,
        ):
            return True
    return False


def confirmation_line(body, quote, item, choices):
    """Match a standalone affirmative line to exactly one current proposal."""
    if not quote or quote != quote.strip() or body.splitlines().count(quote) != 1:
        return False
    prefix, _, suffix = body.partition(quote)
    if any(prefix.count(marker) % 2 for marker in ("```", "~~~")) or body.count(quote) != 1:
        return False
    if prefix.rfind("<!--") > prefix.rfind("-->"):
        return False
    if "?" in quote or WITHDRAWAL.search(prefix + suffix):
        return False
    match = re.fullmatch(r"I confirm[,: ]+(?:that )?(.+)", quote, re.IGNORECASE)
    if not match:
        return False
    return confirms_proposal(match[1], item, choices)


def decisions(result, old, state, comments, warnings, context):
    prior = index(old.get("decisions", []))
    issued = state["issued"]
    rows = []
    used = set()
    for item in sorted(result["decisions"], key=lambda d: d["key"]):
        require(item["before"].strip() != item["after"].strip())
        key, kind = item["key"], item["kind"]
        prefix = KINDS[kind]
        last = prior.get(key)
        if last:
            require(last["kind"] == kind)
            label = last["id"]
        else:
            issued[prefix] += 1
            label = f"{prefix}{issued[prefix]}"
        same = last and all(last[k] == item[k] for k in ("title", "before", "after"))
        number = item["confirmation_comment_id"]
        quote = item["confirmation_quote"]
        require(not number or quote.strip())
        record = {**item, "id": label, "confirmation_comment_id": 0, "reply_hash": ""}
        del record["confirmation_quote"]
        if (
            not number
            and context.get("maintainer_description") is True
            and confirmation_line(context["description"], quote, item, result["decisions"])
            and not withdrawn(comments, "description", {"author": context["author"], "id": 0},
                              label, item, result["decisions"])
        ):
            record["reply_hash"] = "description:" + hashlib.sha256(quote.encode()).hexdigest()
        if number and number in comments:
            stream, reply = comments[number]
            body = reply["body"]
            digest = hashlib.sha256(json.dumps(reply, sort_keys=True).encode()).hexdigest()
            retained = same and last["confirmation_comment_id"] == number and last["reply_hash"] == digest
            fresh = number > old.get("seen", {}).get(stream, 0)
            stated = confirmation_line(body, quote, item, result["decisions"])
            if (
                (number, quote) not in used
                and (retained or (fresh and (same or not last or stated)))
                and (retained or STREAMS[stream] != "review" or reply.get("commit_id") == state["head_sha"])
                and associated(stream, reply, item)
                and (
                    (quote == body and explicit(body, label, item, bool(same), result["decisions"]))
                    or stated
                )
                and not withdrawn(comments, stream, reply, label, item, result["decisions"])
            ):
                record.update(confirmation_comment_id=number, reply_hash=digest)
                used.add((number, quote))
        state["decisions"].append(record)
        if record["confirmation_comment_id"]:
            confirmation = f"[Confirmed by {reply['author']}]({reply['url']})"
        elif record["reply_hash"]:
            url = f"https://github.com/{context['repository']}/pull/{context['number']}"
            confirmation = f"[Confirmed by {context['author']} in description]({url})"
        elif same and not last["reply_hash"]:
            confirmation = "Pending · awaiting the earlier confirmation"
            warnings.append(f"**{label}** · Still awaiting maintainer confirmation.")
        else:
            confirmation = "Pending"
            warnings.append(
                f"**{label}** · Should {md(item['title'])} change from “{md(item['before'])}” "
                f"to “{md(item['after'])}”? A maintainer, including the PR author, can reply “I confirm {label}.”"
            )
        rows.append(
            f"| {label} · {md(item['title'])} | {md(item['before'])} | {md(item['after'])} | {confirmation} |"
        )
    return rows


def specific(text):
    text = text.strip(" .!,:;-")
    return len(text) >= 8 and not re.fullmatch(
        r"(?:n/?a|unknown|none|tbd|todo|missing|not (?:available|verified|provided|tested|applicable)|"
        r"no (?:evidence|tests|proof|details|verification|docs)(?: provided)?|"
        r"(?:all )?(?:ci|suite|tests?) (?:green|pass(?:ed)?)|looks good)",
        text,
        re.IGNORECASE,
    )


def concrete(text):
    """A build, job conclusion or URL alone describes no runtime behavior."""
    text = URL.sub("", text)
    if re.search(
        r"\b(?:build|job|workflow|compilation|tests?) (?:has |was )?(?:completed|succeeded|passed|successful)\b",
        text,
        re.IGNORECASE,
    ):
        return False
    words = terms(text)
    generic = {
        "build",
        "built",
        "completed",
        "complete",
        "ran",
        "installed",
        "successfully",
        "succeeded",
        "succeeds",
        "successful",
        "success",
        "ok",
        "ci",
        "check",
        "checks",
        "test",
        "tests",
        "all",
        "green",
        "pass",
        "passed",
        "passing",
        "job",
        "step",
        "expected",
        "observed",
        "works",
        "worked",
        "verified",
        "as",
        "done",
        "runtime",
    }
    return specific(text) and len(words - generic) >= 2


# Only credit a reported outcome. A plan, partial quotation or a generic check
# summary is insufficient even when it mentions the right scenario.
INCONCLUSIVE = re.compile(
    r"\b(?:will|would|should|could|may|might|must|shall|going to|yet to|tomorrow|later|"
    r"plan(?:ned|ning)?|intend(?:ed)?|expected|expect|pending|unverified|missing|"
    r"unavailable|deferred|untested|unknown|todo|scheduled|awaiting|hypothetical|"
    r"example|previous|prior|old|baseline|not|never|without|no|\w+n['’]t|"
    r"(?:unit |integration )?(?:checks?|tests?|suites?) (?:are |were )?(?:green|passing|passed))\b",
    re.IGNORECASE,
)
OUTCOME = re.compile(
    r"\b(?:took|returned|exited|received|recorded|emitted|rejected|accepted|"
    r"refused|decoded|wrote|read|stored|sent|delivered|produced|printed|"
    r"responded|finished|stopped|completed|elapsed|measured|observed|captured)\b",
    re.IGNORECASE,
)
DURATION = re.compile(
    r"\b(\d+(?:\.\d+)?|zero|one|two|three|four|five|six|seven|eight|nine|ten)"
    r"\s*(ms|milliseconds?|s|secs?|seconds?)\b", re.IGNORECASE
)


def seconds(match):
    value, unit = match.groups()
    return Decimal(WORDS.get(value.lower(), value) + ("e-3" if unit.lower().startswith("m") else ""))


def observed_result(scenario, expected, observed):
    if INCONCLUSIVE.search(observed) or not OUTCOME.search(observed) or "?" in observed:
        return False
    shared = terms(observed) & (terms(scenario) | terms(expected))
    generic = {"was", "all", "from", "tests", "test", "checks", "second", "run", "observed"}
    if not any(word.isalpha() and len(word) > 2 for word in shared - generic):
        return False
    # Compare only a single, explicit deadline against the same subject.
    # Unparsed bounds and qualified or conflicting results need human review.
    limit = re.search(r"\b(?:within|at most|under|less than)\s+", expected, re.IGNORECASE)
    if limit:
        subject = expected[:limit.start()].strip()
        bound = DURATION.fullmatch(expected[limit.end():].rstrip(". "))
        if not subject or not bound:
            return False
        outcome = re.match(
            re.escape(subject) + r"\s+(?:took|(?:finished|completed|stopped|exited) in|measured)\s+",
            observed, re.IGNORECASE,
        )
        if not outcome or not (reading := DURATION.match(observed, outcome.end())):
            return False
        rest = observed[reading.end():].strip()
        if rest not in ("", "."):
            # Allow a separate counted result following the timing, such as
            # "and the receiver recorded one flush". No second duration.
            if not re.fullmatch(
                r"and (?:the )?[\w-]+ (?:recorded|received|sent|emitted|delivered) "
                r"(?:\d+|one|two|three|four|five|six|seven|eight|nine|ten) [\w-]+\.?",
                rest, re.IGNORECASE,
            ) or re.search(r"\b(?:ms|milliseconds?|s|secs?|seconds?|m|mins?|minutes?|h|hours?)\b", rest, re.I):
                return False
        actual, maximum = seconds(reading), seconds(bound)
        if limit[0].strip().lower() in {"under", "less than"}:
            return actual < maximum
        return actual <= maximum
    if DURATION.search(expected) or re.search(r"\b(?:minutes?|hours?|deadline|milliseconds?|seconds?)\b", expected, re.I):
        return False
    # Compare complete claims without treating tense, case or trailing punctuation
    # as a different result. Preserve word order, counts, negation and decimal points.
    forms = {}
    for verb in ("accept", "reject", "record", "deliver", "return", "allow", "fail",
                 "succeed", "report", "block", "pass", "receive", "enable", "disable"):
        past = verb + ("d" if verb.endswith("e") else "ed")
        forms[past] = forms[verb + ("es" if verb.endswith("s") else "s")] = verb
    forms.update(sent="send", sends="send", denied="deny", denies="deny",
                 dropped="drop", drops="drop", emitted="emit", emits="emit")

    def claim(text):
        # Keep comparison signs and units. Only normalize known equivalent words.
        return re.sub(r"\b[a-z]+\b", lambda match: forms.get(match[0], match[0]),
                      " ".join(text.casefold().strip(" .").split()))

    forms.update({word: value for word, value in WORDS.items() if value.isdigit()})
    return claim(expected) == claim(observed)


def cited_observation(body, observed, revision, commit, step_url):
    # Require the quote and its attribution on one line. A SHA elsewhere in
    # an edited description cannot refresh a previous build's measurements.
    if not isinstance(body, str) or (commit and commit != revision):
        return False
    for line in body.splitlines():
        line = line.strip()
        if not line.endswith(observed):
            continue
        prefix = line[:-len(observed)]
        if prefix and not prefix[-1].isspace():
            continue
        attribution = URL.sub("", prefix)
        # Keep the attribution separate from other results. A successful
        # retry quoted at the end must not hide an earlier missed deadline.
        if INCONCLUSIVE.search(attribution) or "?" in prefix:
            continue
        if DURATION.search(attribution) or re.search(
            r"\b(?:minutes?|hours?|failed|timed out|exceeded)\b", attribution, re.I
        ):
            continue
        shas = set(re.findall(r"\b[0-9a-fA-F]{40}\b", line))
        if shas - {revision}:
            continue
        if step_url:
            if step_url in URL.findall(prefix):
                return True
        elif commit == revision or (revision in shas and revision in prefix):
            return True
    return False


def live_proof(detail, context):
    """Validate the quoted observation separately from the model's interpretation."""
    labels = ("Source", "Head", "Scenario", "Expected", "Observed")
    parts = [part.strip().partition(":") for part in detail.split("|")]
    if tuple(key for key, _, _ in parts) != labels:
        return False
    source, revision, scenario, expected, observed = (value.strip() for _, _, value in parts)
    if revision != context["head_sha"] or not all(map(concrete, (scenario, expected, observed))):
        return False
    if not observed_result(scenario, expected, observed):
        return False
    repo_url = f"https://github.com/{context['repository']}/"
    step = STEP.fullmatch(source.removeprefix(repo_url)) if source.startswith(repo_url) else None
    if not step and source != "description" and not re.fullmatch(r"comment-[1-9][0-9]*", source):
        return False
    if step:
        # The caller supplies only current-head runs and rechecks cited URLs at delivery.
        job = source.split("#", 1)[0]
        cited = [check["conclusion"] for check in context["checks"] if check["url"] == job]
        if cited != ["success"]:
            return False
    if "description" not in context:
        return False

    # Keep quote and revision in one source. A step link is independently checked
    # against the current head by the delivery code, never treated as a result.
    candidates = [("description", context["description"], None)]
    candidates.extend((f"comment-{c['id']}", c["body"], c.get("commit_id")) for c in context["comments"])
    return any(
        cited_observation(body, observed, revision, commit, source if step else None)
        for key, body, commit in candidates
        if step or key == source
    )


def matrix(result, old, state, context, warnings, updates, docs_only):
    scope_hold = False
    # A test can describe existing runtime behavior while changing no product code.
    # Check both sides of renames before accepting a scope exemption.
    verification_only = all(
        path.endswith((".md", ".rst", ".txt"))
        or (documentation_tree(path) and path.endswith(".mdx"))
        or (path.startswith("cli/tests/") and path.endswith(".mjs"))
        or path == "cli/scripts/pack-smoke.mjs"
        for file in context["files"]
        for path in (file["filename"], file.get("previous_filename", file["filename"]))
    )
    repo = context["repository"]
    prior = index(old.get("requirements", []))
    by_key = index(state["decisions"])
    rows = []
    for row in result["requirements"]:
        key, change = row["key"], row["change"]
        title = md(row["title"])
        decision = by_key.get(row["decision_key"])
        expected = "product" if change in PRODUCT else "architecture" if change == "architecture" else None
        if expected:
            if not decision or decision["kind"] != expected:
                warnings.append(
                    f"{title} · Identify the {expected} decision and compare the previous and proposed behavior."
                )
            else:
                title += f" ({decision['id']})"
        else:
            require(not row["decision_key"])
        behavioral = change != "non_behavioral"
        proof_optional = verification_only and change in {"non_behavioral", "preserved"}
        gaps, columns = [], []
        for field in CELLS:
            status, detail = row[field]["status"], row[field]["detail"]
            gap = status in {"missing", "fail"} or not specific(detail)
            if field in KINDS:
                gap |= status == "na" and (
                    field == expected
                    or (field == "product" and behavioral and row["architecture"]["status"] == "na")
                )
                fix = f"cite or update the {field} page and its applicable rule"
            elif field == "code":
                gap |= status == "na" and not (proof_optional or (docs_only and not behavioral))
                fix = "identify the implementation that satisfies the requirement"
            elif field == "tests":
                gap |= status != "pass" and not (docs_only and not behavioral and status == "na")
                fix = "show the specific assertion or check and its result"
            else:
                gap |= status == "na" and behavioral and not proof_optional
                if status == "pass":
                    gap |= not live_proof(detail, context)
                    detail = detail.replace(state["head_sha"], state["head_sha"][:12])
                    if not gap and detail.startswith("Source: comment-"):
                        source = detail.split("|", 1)[0].strip()
                        for note in context["comments"]:
                            if source == f"Source: comment-{note['id']}":
                                detail = detail.replace(source, "Source: " + note["url"], 1)
                fix = "show the scenario, inputs, environment, expected and observed results for the reviewed head"
            if status == "na" and proof_optional and field in {"live", "code"} and (
                behavioral or (field == "code" and not docs_only)
            ):
                # The omission needs human judgment even when well explained.
                scope_hold = True
                # Keep the obligation open across reviews. N/A is not proof.
                if not gap:
                    gaps.append(field)
            if gap:
                gaps.append(field)
                warnings.append(f"{title} · {fix}.")
            display = "N/A" if status == "na" else status.capitalize()
            if gap and status == "pass":
                display = "Unverified"
            columns.append(f"{'⚠️ ' if gap else ''}{display} · {evidence(detail, repo)}")
        for field in prior.get(key, {}).get("gaps", []):
            if field not in gaps:
                updates.append(f"{title} · {field} evidence addressed.")
        state["requirements"].append({"key": key, "title": row["title"], "change": change, "gaps": gaps})
        rows.append(f"| {title} · {change.replace('_', ' ')} | " + " | ".join(columns) + " |")
    return rows, scope_hold


def findings(result, old, state, names, updates):
    prior = index(old.get("findings", []))
    current = index(result["findings"])
    resolved = index(result["resolved"])
    for key, item in prior.items():
        if (
            key not in resolved
            and item["severity"] != "INFO"
            and (key not in current or current[key]["severity"] == "INFO")
        ):
            current[key] = item
    inline, notes = [], []
    for key, item in current.items():
        path, start, end = (item[k] for k in ("path", "start_line", "line"))
        if path:
            path_ok(path)
            require(1 <= start <= end)
        else:
            require(start == end == 0)
        severity = item["severity"]
        body = f"{LEVELS[severity]} {evidence(item['body'], state['repository'])}"
        if key in prior:
            body += " (revisited)"
        elif path:
            require(path in names)
            inline.append({"path": path, "start_line": start, "line": end, "body": body})
        location = f" · {md(path)} L{end}" if path else ""
        if key in prior or not path:
            notes.append(body + location)
        state["findings"].append(item.copy())
    for key, item in resolved.items():
        require(specific(item["evidence"]))
        updates.append(f"Resolved {md(key)} · {evidence(item['evidence'], state['repository'])}")
    return inline, notes


def finding_details(result, repo, *, blockers_only=False):
    """Render validated findings as inert text for the Actions job summary."""
    rows = []
    for item in result["findings"]:
        if blockers_only and item["severity"] == "INFO":
            continue
        path = md(item["path"]) or "General"
        location = f"{path} L{item['start_line']}–{item['line']}" if item["path"] else path
        rows.append(f"- {LEVELS[item['severity']]} {md(item['key'])} · {location} · "
                    + evidence(item["body"], repo))
    return "\n\n".join(rows)


def overflow_review(previous, context, result, run_id):
    """Keep an explicit unresolved hold even when no individual key will fit."""
    state = dict(previous) if previous else {
        **{key: context[key] for key in ("repository", "number", "base_sha", "head_sha")},
        "issued": {"P": 0, "A": 0}, "seen": {}, "decisions": [], "requirements": [],
    }
    retained = [f for f in state.get("findings", []) if not f["key"].startswith("review-overflow-")]
    keys = set(index(state["decisions"] + state["requirements"] + retained))
    key = next(f"review-overflow-{i}" for i in range(len(keys) + 1)
               if f"review-overflow-{i}" not in keys)
    state["findings"] = retained + [dict(
        key=key, severity="ERROR", path="", start_line=0, line=0,
        body=f"Check run {run_id} and earlier overflow reviews. Resolve all blockers with evidence.",
    )]
    history({**context, "previous": state})
    problems = [f["key"] for f in result["findings"] if f["severity"] != "INFO"]
    return {"state": state, "verdict": "REQUEST_CHANGES", "findings": [],
            "details": finding_details(result, context["repository"]),
            "summary": "## Struct Review · Incomplete\n\nHuman review required. "
                       "Review history could not retain each new blocker. "
                       f"Resolve {key} with evidence for all prior and current blockers"
                       + (": " + ", ".join(problems) if problems else ".")}


def partial_review(result, context, previous, run_id, *, omitted=None):
    """Report established findings without resolving prior ones or granting approval."""
    reason = ("GitHub did not supply a complete file list for inline comments."
              if context.get("summary_only") else "Review coverage is incomplete.")
    if omitted:
        reason = f"Revisit **{omitted}** on `{context['head_sha']}` or explain its withdrawal with evidence."
    lines = ["## Struct Review · Incomplete", "", md(result["summary"]), "",
             reason + " Human review required."]
    # An incomplete pass cannot certify, retract or downgrade anything.
    # Keep prior decision IDs, requirement gaps and confirmation watermarks.
    pending = index(previous.get("findings", []))
    details = ""
    for item in result["findings"]:
        severity = item["severity"]
        if severity != "INFO":
            if pending.get(item["key"], {}).get("severity") != "ERROR":
                pending[item["key"]] = item.copy()
        location = f" · {md(item['path'])} L{item['line']}" if item["path"] else ""
        lines.append(f"- {LEVELS[severity]} {evidence(item['body'], context['repository'])}{location}")
    adverse = any(f["severity"] != "INFO" for f in pending.values())
    state = previous
    if adverse:
        state = dict(previous) if previous else {
            **{key: context[key] for key in ("repository", "number", "base_sha", "head_sha")},
            "issued": {"P": 0, "A": 0}, "seen": {}, "decisions": [], "requirements": [],
        }
        state["findings"] = list(pending.values())
        # Reserve space for earlier decisions. If retaining the full prose
        # would exceed the marker limit, keep every blocking key and level.
        if len(json.dumps(state)) > 21000 or len(state["findings"]) > 50:
            details = finding_details(result, context["repository"], blockers_only=True)
            current_keys = {f["key"] for f in result["findings"] if f["severity"] != "INFO"}
            # Keep the original reference when a subsequent pass omits an open item.
            state["findings"] = [
                dict(f, body=(f"See run {run_id} for this blocker." if f["key"] in current_keys
                              else f["body"] if f["body"].startswith("See run ")
                              else "Review this key in its original PR review."),
                     path="", start_line=0, line=0)
                for f in state["findings"] if f["severity"] != "INFO"
            ]
        history({**context, "previous": state})
    lines.extend(["", "<details><summary>Verification · incomplete</summary>", "",
                  f"Reviewed `{context['head_sha']}` against `{context['base_sha']}`.",
                  "Open warnings and errors carry forward to the next review.", "", "</details>"])
    summary = "\n".join(lines)
    if len(summary.encode()) > 32000:
        details = finding_details(result, context["repository"])
        summary = (f"## Struct Review · Incomplete\n\n{reason} Human review required. "
                   "Findings exceed the comment size limit.")
        if adverse:
            summary += " Open blockers: " + ", ".join(
                f["key"] for f in state["findings"] if f["severity"] != "INFO"
            )
    return {"summary": summary, "findings": [], "state": state, "details": details,
            "verdict": "REQUEST_CHANGES" if adverse else "COMMENT"}


def evaluate(result, context, *, run_id=0):
    """Return a recommendation only. Never count this as a CI or human approval."""
    previous = {}
    validated = False
    try:
        validate_context(context)
        previous = history(context)
        validate(result, SCHEMA)
        require(all(result[k] == context[k] for k in ("base_sha", "head_sha")))
        for f in result["findings"]:
            if f["path"]:
                path_ok(f["path"])
                require(1 <= f["start_line"] <= f["line"])
            else:
                require(f["start_line"] == f["line"] == 0)
        validated = True
        if not result["complete"] or context.get("summary_only"):
            return partial_review(result, context, previous, run_id)
        names, reasons = eligibility(context, result)
        old, new = {}, {}
        for section in ("decisions", "requirements", "findings"):
            for source, keys in ((previous, old), (result, new)):
                for item in source.get(section, []):
                    key = item["key"]
                    require(key not in keys)
                    keys[key] = section
        resolved = index(result["resolved"])
        require(resolved.keys() <= old.keys() - new.keys())
        for key, section in old.items():
            require(key not in new or new[key] == section)
            if section != "findings" and key not in new and key not in resolved:
                return partial_review(result, context, previous, run_id, omitted=key)

        seen, comments = replies(context, previous)
        state = {key: context[key] for key in ("repository", "number", "base_sha", "head_sha")}
        state.update(
            issued=dict(previous.get("issued", {"P": 0, "A": 0})),
            seen=seen,
            decisions=[],
            requirements=[],
            findings=[],
        )
        warnings, updates = [], []
        choices = decisions(result, previous, state, comments, warnings, context)
        questions = list(warnings)
        rows, scope_hold = matrix(
            result,
            previous,
            state,
            context,
            warnings,
            updates,
            all(path.lower().endswith(PROSE) for file in context["files"]
                for path in (file["filename"], file.get("previous_filename", file["filename"]))),
        )
        inline, notes = findings(result, previous, state, names, updates)
        if scope_hold:
            reasons.append("confirm verification scope")
        # A comment alone would leave an earlier approval on this head active.
        blocked = warnings or (scope_hold and context.get("prior_approval")) or any(
            f["severity"] != "INFO" for f in state["findings"]
        )
        verdict = "REQUEST_CHANGES" if blocked else "COMMENT" if reasons else "APPROVE"
        # Preserve the full report even when INFO text cannot fit in the marker.
        compact = any(f["severity"] == "INFO" for f in state["findings"]) and (
            len(json.dumps(state)) > 21000 or len(state["findings"]) > 50
        )
        if compact:
            notes, inline = [], []
        # GitHub owns the review state. A policy hold must not masquerade
        # as a second set of code findings or a submitted change request.
        lines = [md(result["summary"])]
        if notes or questions:
            lines.extend(["", *[f"- {note}" for note in notes],
                          *[f"- {LEVELS['WARNING']} {q}" for q in questions]])
        caption = "Verification"
        if len(warnings) > len(questions):
            caption += " · check evidence"
        lines.extend([
            "",
            f"<details><summary>{caption}</summary>",
            "",
            f"Reviewed `{state['head_sha']}` against `{state['base_sha']}`.",
        ])
        if reasons:
            lines += ["", "**Human review required** · " + ", ".join(reasons) + "."]
        if choices:
            lines += [
                "",
                "| Decision | Before | After | Confirmation |",
                "| --- | --- | --- | --- |",
                *choices,
            ]
        lines += [
            "",
            "| Requirement | Product docs | Architecture docs | Code | Tests | Live evidence |",
            "| --- | --- | --- | --- | --- | --- |",
            *rows,
        ]
        if warnings[len(questions):]:
            lines += ["", "**Evidence to check**", *[f"- {w}" for w in warnings[len(questions):]]]
        if updates:
            lines += ["", "### Re-review", *[f"- {update}" for update in updates]]
        lines += ["", "</details>"]
        summary = "\n".join(lines)
        if compact:
            summary += "\n\n### Findings\n\n" + finding_details(state, context["repository"])
            state["findings"] = [f for f in state["findings"] if f["severity"] != "INFO"]
        try:
            history({**context, "previous": state})
        except HistoryOverflow:
            # Preserve the existing per-finding recovery when possible.
            if not questions and any(
                f["severity"] != "INFO" for f in result["findings"]
            ):
                raise
            if blocked:
                hold = overflow_review(previous, context, result, run_id)
                hold["details"] = summary
                hold["findings"] = inline
                return hold
            # Oversized evidence alone cannot grant approval.
            state, compact = previous, True
        if compact or len(summary.encode()) > 32000:
            # Keep the complete rendered evidence, findings and resolution history.
            # Never upgrade an oversized result to an approval.
            preview = [md(result["summary"]), "", "Human review required. "
                       "The full verification table is linked below."]
            for question in questions:
                entry = f"- {LEVELS['WARNING']} {question}"
                if len("\n".join([*preview, entry]).encode()) > 30000:
                    break
                preview.append(entry)
            return {"summary": "\n".join(preview), "details": summary,
                    "verdict": "REQUEST_CHANGES" if blocked else "COMMENT",
                    "findings": inline, "state": state}
        return {"summary": summary, "verdict": verdict, "findings": inline, "state": state}
    except (ValueError, KeyError, TypeError, AttributeError, OverflowError):
        if validated and any(f["severity"] != "INFO" for f in result["findings"]):
            # A malformed matrix must never discard separately validated
            # findings. Never consume resolutions from a partial pass.
            try:
                reserved = {
                    item["key"] for source in (previous, result)
                    for group in ("requirements", "decisions") for item in source.get(group, [])
                }
                require(not any(f["key"] in reserved for f in result["findings"]))
                return partial_review(result, context, previous, run_id)
            except ValueError:
                # A union beyond the supported key count or a collision
                # with a previous decision cannot be encoded safely.
                return overflow_review(previous, context, result, run_id)
        return {
            "summary": "## Struct Review · Incomplete\n\nThe review data could not be verified. "
            "Please request a fresh review. Human review is required.",
            "verdict": "COMMENT",
            "findings": [],
            "state": previous,
        }
