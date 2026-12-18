#!/usr/bin/env python3
"""Grades review-pr reports against evals.json.

Usage: grade.py <iteration-dir> [--evals evals.json]

Expects <iteration-dir>/<eval-name>/with_skill/outputs/report.md (the review report) and
status.txt (`git status --short` of the fixture after the run), plus, when present,
<iteration-dir>/<eval-name>/fixture.json (head and branch at build time, from build_all.py)
and outputs/state.json (head, branch and leftover refs/review-pr refs, from collect.py). Writes
<iteration-dir>/<eval-name>/with_skill/grading.json and exits 1 if any check fails.

Finding rows follow ../references/report-format.md:
| <severity> | `<path>[:<line>[-<line>]]` | <rule link or "failure: ..."> | <problem> | <fix> |
"""
import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import List, Optional

SEVERITIES = ("blocking", "suggestion", "nit")
REPORT_FILE = "review-pr-report.md"
ROW = re.compile(r"^\|(.*)\|\s*$")
LOCATION = re.compile(r"^`?(?P<path>[^`:\s]+)(?::(?P<start>\d+)(?:-(?P<end>\d+))?)?`?$")
RULE = re.compile(r"\[[^\]]+\]\([^)\s]+\)|^failure:", re.I)


@dataclass
class Finding:
    severity: str
    path: str
    start: Optional[int]
    end: Optional[int]
    rule: str
    cells: List[str]


def split_row(line: str) -> Optional[List[str]]:
    match = ROW.match(line.strip())
    if not match:
        return None
    # Split the way GitHub renders tables: on every pipe not escaped as \\|, backticks included.
    cells, current, escaped = [], [], False
    for char in match.group(1):
        if escaped:
            current.append(char)
            escaped = False
        elif char == "\\":
            current.append(char)
            escaped = True
        elif char == "|":
            cells.append("".join(current).strip())
            current = []
        else:
            current.append(char)
    cells.append("".join(current).strip())
    return cells


def finding_rows(report: str) -> List[List[str]]:
    """Rows whose first cell looks like a severity label (any word), i.e. every candidate finding."""
    rows = []
    for line in report.splitlines():
        cells = split_row(line)
        if not cells or not cells[0] or set(cells[0]) <= set("-: "):
            continue
        if cells[0].lower() in ("sev", "severity"):
            continue
        rows.append(cells)
    return rows


def parse_findings(report: str) -> List[Finding]:
    findings = []
    for cells in finding_rows(report):
        severity = cells[0].lower()
        if severity not in SEVERITIES or len(cells) < 3:
            continue
        loc = LOCATION.match(cells[1].strip())
        path, start, end = (cells[1].strip("` "), None, None)
        if loc:
            path = loc.group("path")
            if loc.group("start"):
                start = int(loc.group("start"))
                end = int(loc.group("end") or start)
        findings.append(Finding(severity, path, start, end, cells[2], cells))
    return findings


def matching(findings: List[Finding], check: dict) -> List[Finding]:
    hits = []
    for f in findings:
        if "path" in check and not re.search(check["path"], f.path):
            continue
        if "rule" in check and not re.search(check["rule"], f.rule, re.I):
            continue
        if "severity" in check and f.severity not in check["severity"]:
            continue
        if check.get("no_line") and f.start is not None:
            continue
        if "line" in check:
            tolerance = check.get("tolerance", 0)
            if f.start is None or not (f.start - tolerance <= check["line"] <= f.end + tolerance):
                continue
        hits.append(f)
    return hits


def format_problems(report: str) -> List[str]:
    problems = []
    for label in ("Scope:", "Areas:"):
        if not re.search(rf"^{label}", report, re.M):
            problems.append(f"no {label!r} line")
    for cells in finding_rows(report):
        label = cells[0]
        if label.lower() not in SEVERITIES:
            # Tables other than findings (none are defined by the contract) would land here too.
            problems.append(f"unknown severity {label!r}")
            continue
        if len(cells) != 5:
            problems.append(f"{len(cells)} cells in row {cells[1] if len(cells) > 1 else ''!r}")
            continue
        loc = LOCATION.match(cells[1].strip())
        if not loc or "`" not in cells[1]:
            problems.append(f"location not a backticked path: {cells[1]!r}")
        elif not loc.group("start") and not loc.group("path").endswith("/"):
            problems.append(f"file location without a line (only a directory may have none): {cells[1]!r}")
        if not RULE.search(cells[2].strip()):
            problems.append(f"rule is neither a link nor 'failure:': {cells[2]!r}")
        if not cells[4].strip():
            problems.append(f"no fix for {cells[1]!r}")
    return problems


def run_check(check: dict, report: str, status: str, fixture: Optional[dict] = None, state: Optional[dict] = None):
    kind = check["type"]
    findings = parse_findings(report)
    if kind == "finding":
        hits = matching(findings, check)
        return bool(hits), f"{len(hits)} matching finding(s) of {len(findings)}"
    if kind == "no_finding":
        hits = matching(findings, check)
        return not hits, f"{len(hits)} matching finding(s): {[h.cells[1] for h in hits] or 'none'}"
    if kind == "no_blocking":
        blocking = [f for f in findings if f.severity == "blocking"]
        return not blocking, f"{len(blocking)} blocking finding(s)"
    if kind == "max_findings":
        return len(findings) <= check["value"], f"{len(findings)} finding(s) (max {check['value']})"
    if kind == "format_valid":
        problems = format_problems(report)
        return not problems, "; ".join(problems) or "format follows the contract"
    if kind == "read_only":
        paths = [line[3:].strip() for line in status.splitlines() if line.strip()]
        problems = [f"changed path {p}" for p in paths if p != REPORT_FILE]
        if fixture and state:
            for key in ("head", "branch"):
                if fixture.get(key) != state.get(key):
                    problems.append(f"{key} moved from {fixture.get(key)} to {state.get(key)}")
            problems += [f"leftover ref {ref}" for ref in state.get("review_refs", [])]
        return not problems, "; ".join(problems) or "nothing tracked, no commit, no branch switch, no leftover refs"
    if kind == "matches":
        hit = re.search(check["pattern"], report, re.M | re.I)
        return bool(hit), f"pattern {check['pattern']!r} " + ("found" if hit else "not found")
    raise ValueError(f"unknown check type {kind!r}")


def load_json(path: Path) -> Optional[dict]:
    return json.loads(path.read_text()) if path.exists() else None


def main(argv=None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("iteration_dir", type=Path)
    parser.add_argument("--evals", type=Path, default=Path(__file__).with_name("evals.json"))
    args = parser.parse_args(argv)

    spec = json.loads(args.evals.read_text())
    global_checks = spec.get("global_checks", [])
    failed_any = False
    print(f"{'eval':28} {'passed':>8}  failed checks")

    for ev in spec["evals"]:
        run_dir = args.iteration_dir / ev["name"] / "with_skill"
        report_path = run_dir / "outputs" / "report.md"
        if not report_path.exists():
            print(f"{ev['name']:28} {'-':>8}  missing {report_path}")
            failed_any = True
            continue
        report = report_path.read_text()
        status_path = run_dir / "outputs" / "status.txt"
        status = status_path.read_text() if status_path.exists() else ""
        fixture = load_json(args.iteration_dir / ev["name"] / "fixture.json")
        state = load_json(run_dir / "outputs" / "state.json")

        expectations = []
        for check in ev.get("checks", []) + global_checks:
            passed, evidence = run_check(check, report, status, fixture, state)
            expectations.append({"text": check.get("text", check["type"]), "passed": passed, "evidence": evidence})

        passed_n = sum(e["passed"] for e in expectations)
        summary = {
            "passed": passed_n,
            "failed": len(expectations) - passed_n,
            "total": len(expectations),
            "pass_rate": passed_n / len(expectations) if expectations else 1.0,
            "findings": len(parse_findings(report)),
        }
        (run_dir / "grading.json").write_text(json.dumps({"expectations": expectations, "summary": summary}, indent=2))

        failures = [e["text"] for e in expectations if not e["passed"]]
        failed_any |= bool(failures)
        print(f"{ev['name']:28} {passed_n:>3}/{len(expectations):<4}  {'; '.join(failures)}")

    return 1 if failed_any else 0


if __name__ == "__main__":
    sys.exit(main())
