#!/usr/bin/env python3
"""Collects the skill's outputs from each fixture for grade.py.

Usage: collect.py <iteration-dir> [--evals evals.json]

For every case, copies <case>/repo/review-pr-report.md to <case>/with_skill/outputs/report.md,
writes `git status --short` of the fixture to outputs/status.txt, and writes its head, branch and
any leftover refs/review-pr refs to outputs/state.json. Run it after /review-pr
has run in every fixture built by build_all.py.
"""
import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True).stdout.strip()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("iteration_dir", type=Path)
    parser.add_argument("--evals", type=Path, default=HERE / "evals.json")
    args = parser.parse_args(argv)

    missing = 0
    for ev in json.loads(args.evals.read_text())["evals"]:
        case_dir = args.iteration_dir / ev["name"]
        repo, outputs = case_dir / "repo", case_dir / "with_skill" / "outputs"
        outputs.mkdir(parents=True, exist_ok=True)
        report = repo / "review-pr-report.md"
        if report.exists():
            shutil.copyfile(report, outputs / "report.md")
        else:
            missing += 1
            print(f"{ev['name']}: no review-pr-report.md in {repo}", file=sys.stderr)
        status = subprocess.run(["git", "-C", str(repo), "status", "--short"], capture_output=True, text=True)
        (outputs / "status.txt").write_text(status.stdout)
        state = {
            "head": git(repo, "rev-parse", "HEAD"),
            "branch": git(repo, "rev-parse", "--abbrev-ref", "HEAD"),
            "review_refs": git(repo, "for-each-ref", "--format=%(refname)", "refs/review-pr/").splitlines(),
        }
        (outputs / "state.json").write_text(json.dumps(state, indent=2))
        print(f"{ev['name']}: collected ({len(status.stdout.splitlines())} status line(s))")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
