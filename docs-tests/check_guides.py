"""Keep every self-hosting guide reachable through the site's navigation."""
from collections import Counter
import json
import re
from pathlib import Path

root = Path(__file__).resolve().parents[1] / "docs"
navigation = json.loads((root / "docs.json").read_text())["navigation"]


def pages(node):
    if isinstance(node, str):
        if node.startswith("self-hosting/"):
            yield node
    elif isinstance(node, list):
        for child in node:
            yield from pages(child)
    elif isinstance(node, dict):
        for key in ("tabs", "groups", "pages"):
            yield from pages(node.get(key))


def main():
    guides = {
        path.relative_to(root).with_suffix("").as_posix()
        for path in (root / "self-hosting").rglob("*")
        if path.is_file() and path.suffix in (".md", ".mdx")
    }
    # These guides also open directly from the repository on GitHub.
    paths = [root.parent / name for name in ("README.md", "CONTRIBUTING.md")]
    for path in [*paths, *(root / "self-hosting").glob("*.md")]:
        for link in re.findall(r"\]\(([^)#]+)", path.read_text()):
            if "://" in link or link.startswith("mailto:"):
                continue
            if link.startswith("/") or not (path.parent / link).exists():
                raise SystemExit(f"Broken repository link in {path.name}: {link}")
    counts = Counter(pages(navigation))
    if "self-hosting/quick-start" not in guides:
        raise SystemExit("Missing the self-hosting quick start")
    if counts != Counter(guides):
        raise SystemExit(
            f"Missing from navigation {sorted(guides - counts.keys())}, "
            f"missing from disk {sorted(counts.keys() - guides)}, "
            f"duplicates {sorted(p for p, n in counts.items() if n > 1)}"
        )
    print(f"Checked {len(guides)} self-hosting pages in the site navigation")


if __name__ == "__main__":
    main()
