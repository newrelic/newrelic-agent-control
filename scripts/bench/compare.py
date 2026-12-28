#!/usr/bin/env python3
"""Compares two benchmark result directories and prints a markdown table of the medians.

Usage: compare.py BASELINE_DIR NEW_DIR [--min-change PERCENT]

Each directory is the output of one `ac-bench run` (for example `bench-results/latency`). Only the
metrics and sub-agent counts present in both are shown. Rows whose change is below
`--min-change` percent (default 0, show everything) are left out.
"""
import argparse
import json
from pathlib import Path


def load(directory):
    results = {}
    for path in sorted(Path(directory).glob("*.json")):
        if path.name == "host.json":
            continue
        data = json.loads(path.read_text())
        for metric, stats in data["metrics"].items():
            results[(data["scenario"], data["sub_agents"], metric)] = stats["median"]
    return results


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("baseline")
    parser.add_argument("new")
    parser.add_argument("--min-change", type=float, default=0.0)
    args = parser.parse_args()

    before, after = load(args.baseline), load(args.new)
    print("| scenario | agents | metric | baseline | new | change |")
    print("|---|---|---|---|---|---|")
    for key in sorted(before.keys() & after.keys()):
        old, new = before[key], after[key]
        change = (new - old) / old * 100 if old else 0.0
        if abs(change) < args.min_change:
            continue
        scenario, agents, metric = key
        print(f"| {scenario} | {agents} | {metric} | {old:.1f} | {new:.1f} | {change:+.1f}% |")


if __name__ == "__main__":
    main()
