#!/usr/bin/env python3
"""Builds the fixture repo for every case in evals.json.

Usage: build_all.py <iteration-dir> [--evals evals.json] [--only <name> ...]

Run from the root of a newrelic-agent-control clone that has every case's commit in its
history (or set REVIEW_PR_REPO). Each fixture lands in <iteration-dir>/<name>/repo, ready
for /review-pr to run inside it, and the outputs directory the grader reads is created next
to it at <iteration-dir>/<name>/with_skill/outputs. The head commit and branch of each fixture are
recorded in <iteration-dir>/<name>/fixture.json, so the grader can tell whether a run moved them.
"""
import argparse
import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def git(repo: Path, *args: str) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True).stdout.strip()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("iteration_dir", type=Path)
    parser.add_argument("--evals", type=Path, default=HERE / "evals.json")
    parser.add_argument("--only", nargs="*", default=None)
    args = parser.parse_args(argv)

    spec = json.loads(args.evals.read_text())
    failed = 0
    for ev in spec["evals"]:
        if args.only and ev["name"] not in args.only:
            continue
        case_dir = args.iteration_dir.resolve() / ev["name"]
        (case_dir / "with_skill" / "outputs").mkdir(parents=True, exist_ok=True)
        cmd = ["bash", str(HERE / "build_fixture.sh"), ev["commit"], str(case_dir / "repo"), ev.get("branch", "feature")]
        if ev.get("seed"):
            cmd.append(str(HERE / ev["seed"]))
        result = subprocess.run(cmd, capture_output=True, text=True)
        if result.returncode != 0:
            failed += 1
            print(f"{ev['name']}: FAILED\n{result.stderr.strip()}", file=sys.stderr)
        else:
            repo = case_dir / "repo"
            state = {
                "head": git(repo, "rev-parse", "HEAD"),
                "branch": git(repo, "rev-parse", "--abbrev-ref", "HEAD"),
            }
            (case_dir / "fixture.json").write_text(json.dumps(state, indent=2))
            print(f"{ev['name']}: {result.stdout.strip()}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
