#!/usr/bin/env python3
"""Fails if the review-pr skill restates rule text from the repository's convention docs.

Usage: no_copied_rules.py [--repo <repo-root>] [--skill <skill-dir>] [--words 8] [--self-test]

The skill must link to the conventions, never copy them. This compares every run of N
consecutive words (default 8) in the skill's markdown files with the governing docs and
reports each shared run. Code spans, links and file paths are ignored on both sides, so
naming a file or quoting an identifier is not a copy.
"""
import argparse
import re
import sys
from pathlib import Path

GOVERNING = [
    "CLAUDE.md",
    "CONTRIBUTING.md",
    "docs/RELEASE.md",
    ".changelog/TEMPLATE.yaml",
    "docs/style/*.md",
    ".claude/skills/docs-sync/SKILL.md",
]
CODE_BLOCK = re.compile(r"```.*?```", re.S)
CODE_SPAN = re.compile(r"`[^`\n]*`")
LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
WORD = re.compile(r"[a-z0-9']+")


def words(text: str):
    text = CODE_BLOCK.sub(" ", text)
    text = CODE_SPAN.sub(" ", text)
    text = LINK.sub(r"\1", text)
    return WORD.findall(text.lower())


def shingles(tokens, n):
    return {" ".join(tokens[i : i + n]) for i in range(len(tokens) - n + 1)}


def copied_runs(skill_text: str, governing_text: str, n: int):
    return sorted(shingles(words(skill_text), n) & shingles(words(governing_text), n))


def governing_files(repo: Path):
    for pattern in GOVERNING:
        yield from sorted(repo.glob(pattern))


def self_test() -> int:
    rule = "Error messages must begin with a lowercase letter and should not end with a period."
    copied = f"Check that {rule[0].lower()}{rule[1:]}"
    routed = "Check error messages against [errors.md](docs/style/errors.md#error-messages)."
    assert copied_runs(copied, rule, 8), "a copied sentence must be detected"
    assert not copied_runs(routed, rule, 8), "a link to the rule must not be a copy"
    assert not copied_runs("see `docs/style/errors.md` and `logs.md`", "see `docs/style/errors.md` and `logs.md`", 3)
    print("self-test passed")
    return 0


def main(argv=None) -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", type=Path, default=None, help="repository root (default: the current directory)")
    parser.add_argument("--skill", type=Path, default=here.parent)
    parser.add_argument("--words", type=int, default=8)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()

    repo = args.repo or Path.cwd()
    sources = list(governing_files(repo))
    if not any(p.name == "errors.md" for p in sources):
        print(f"no docs/style found under {repo}; pass --repo <newrelic-agent-control root>", file=sys.stderr)
        return 2
    skill_files = [p for p in sorted(args.skill.rglob("*.md")) if "evals" not in p.relative_to(args.skill).parts]

    hits = 0
    for skill_file in skill_files:
        skill_text = skill_file.read_text()
        for source in sources:
            for run in copied_runs(skill_text, source.read_text(), args.words):
                hits += 1
                print(f"{skill_file.relative_to(args.skill)}: copies {source.relative_to(repo)}: \"{run}\"")
    checked = ", ".join(str(p.relative_to(args.skill)) for p in skill_files)
    print(f"{hits} copied run(s) of {args.words}+ words; checked {checked} against {len(sources)} governing file(s)")
    return 1 if hits else 0


if __name__ == "__main__":
    sys.exit(main())
