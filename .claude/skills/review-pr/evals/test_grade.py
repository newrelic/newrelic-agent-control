#!/usr/bin/env python3
"""Unit tests for grade.py. Run with: python3 -m unittest test_grade.py (from this directory)."""
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import grade  # noqa: E402

REPORT = """# Review: feature against main

Scope: branch, 2 commits, 4 files changed (3 reviewed, 1 out of scope).
Areas: Rust code, Docs, Changelog.

## Blocking

| Sev | Location | Rule | Problem | Fix |
|---|---|---|---|---|
| blocking | `agent-control/src/cli/on_host/repair_permissions.rs:44` | [errors.md: Error messages](docs/style/errors.md#error-messages) | `"The command..."` starts with a capital letter | `"the command must run with elevated permissions"` |
| blocking | `docs/DEVELOPMENT.md:261` | [docs-sync](.claude/skills/docs-sync/SKILL.md) | doc says `--path`; evidence: `agent-control/src/cli/on_host/repair_permissions.rs:21` | say `--dir` |
| blocking | `.changelog/` | [RELEASE.md: Change files](docs/RELEASE.md#change-files-changelog) | user-facing change without a change file | add `.changelog/repair-permissions.yaml` |

## Suggestions

| Sev | Location | Rule | Problem | Fix |
|---|---|---|---|---|
| suggestion | `fs/src/win_permissions.rs:270-278` | [logs.md: Log messages](docs/style/logs.md#log-messages) | ends with a period | drop the period |

## Counts

Findings: 3 blocking, 1 suggestion, 0 nit. Dropped: 0.
"""

CLEAN = """# Review: feature against main

Scope: branch, 1 commit, 2 files changed (2 reviewed, 0 out of scope).
Areas: Dependencies.

No findings.
"""


class ParseTest(unittest.TestCase):
    def test_parses_every_finding_row(self):
        findings = grade.parse_findings(REPORT)
        self.assertEqual([f.severity for f in findings], ["blocking", "blocking", "blocking", "suggestion"])

    def test_parses_location_with_single_line(self):
        finding = grade.parse_findings(REPORT)[0]
        self.assertEqual(finding.path, "agent-control/src/cli/on_host/repair_permissions.rs")
        self.assertEqual((finding.start, finding.end), (44, 44))

    def test_parses_location_with_range(self):
        finding = grade.parse_findings(REPORT)[3]
        self.assertEqual((finding.start, finding.end), (270, 278))

    def test_parses_location_without_line(self):
        finding = grade.parse_findings(REPORT)[2]
        self.assertEqual(finding.path, ".changelog/")
        self.assertIsNone(finding.start)

    def test_header_rows_are_not_findings(self):
        self.assertEqual(grade.parse_findings(CLEAN), [])


class CheckTest(unittest.TestCase):
    def run_check(self, check, report=REPORT, status="?? review-pr-report.md\n"):
        return grade.run_check(check, report, status)[0]

    def test_finding_matches_path_line_and_rule(self):
        check = {"type": "finding", "path": r"repair_permissions\.rs$", "line": 44, "rule": r"errors\.md"}
        self.assertTrue(self.run_check(check))

    def test_finding_fails_on_wrong_line(self):
        check = {"type": "finding", "path": r"repair_permissions\.rs$", "line": 45, "rule": r"errors\.md"}
        self.assertFalse(self.run_check(check))

    def test_finding_fails_on_wrong_rule(self):
        check = {"type": "finding", "path": r"repair_permissions\.rs$", "line": 44, "rule": r"logs\.md"}
        self.assertFalse(self.run_check(check))

    def test_finding_line_inside_range(self):
        check = {"type": "finding", "path": r"win_permissions\.rs$", "line": 277, "rule": r"logs\.md"}
        self.assertTrue(self.run_check(check))

    def test_finding_severity_filter(self):
        check = {"type": "finding", "path": r"win_permissions\.rs$", "rule": r"logs\.md", "severity": ["blocking"]}
        self.assertFalse(self.run_check(check))

    def test_finding_without_line_requirement(self):
        check = {"type": "finding", "path": r"^\.changelog", "rule": r"RELEASE\.md"}
        self.assertTrue(self.run_check(check))

    def test_no_finding(self):
        self.assertTrue(self.run_check({"type": "no_finding", "rule": r"naming\.md"}))
        self.assertFalse(self.run_check({"type": "no_finding", "rule": r"RELEASE\.md"}))

    def test_no_blocking(self):
        self.assertFalse(self.run_check({"type": "no_blocking"}))
        self.assertTrue(self.run_check({"type": "no_blocking"}, report=CLEAN))

    def test_max_findings(self):
        self.assertTrue(self.run_check({"type": "max_findings", "value": 4}))
        self.assertFalse(self.run_check({"type": "max_findings", "value": 3}))

    def test_format_valid_accepts_contract(self):
        self.assertTrue(self.run_check({"type": "format_valid"}))
        self.assertTrue(self.run_check({"type": "format_valid"}, report=CLEAN))

    def test_format_valid_rejects_rule_without_link(self):
        bad = REPORT.replace("[errors.md: Error messages](docs/style/errors.md#error-messages)", "style guide")
        self.assertFalse(self.run_check({"type": "format_valid"}, report=bad))

    def test_format_valid_accepts_failure_rule(self):
        ok = REPORT.replace("[errors.md: Error messages](docs/style/errors.md#error-messages)", "failure: panics on empty input")
        self.assertTrue(self.run_check({"type": "format_valid"}, report=ok))

    def test_format_valid_rejects_missing_scope(self):
        self.assertFalse(self.run_check({"type": "format_valid"}, report=REPORT.replace("Scope:", "Range:")))

    def test_format_valid_rejects_unknown_severity(self):
        bad = REPORT.replace("| suggestion | `fs/", "| major | `fs/")
        self.assertFalse(self.run_check({"type": "format_valid"}, report=bad))

    def test_read_only(self):
        self.assertTrue(self.run_check({"type": "read_only"}))
        self.assertTrue(self.run_check({"type": "read_only"}, status=""))
        self.assertFalse(self.run_check({"type": "read_only"}, status=" M docs/CONFIG.md\n?? review-pr-report.md\n"))

    def test_escaped_pipe_stays_in_its_cell(self):
        row = "| nit | `a.rs:3` | [naming.md: General](docs/style/naming.md#general) | either a \\| b reads badly | `a or b` |"
        self.assertEqual(len(grade.split_row(row)), 5)
        self.assertTrue(self.run_check({"type": "format_valid"}, report=CLEAN.replace("No findings.", row)))

    def test_cells_split_like_github_tables(self):
        # GitHub splits on every unescaped pipe, backticks included, so only \\| keeps a pipe in a cell.
        unescaped = "| nit | `a.rs:3` | [naming.md: General](docs/style/naming.md#general) | `x | y` | `x` |"
        self.assertEqual(len(grade.split_row(unescaped)), 6)
        escaped = "| nit | `a.rs:3` | [naming.md: General](docs/style/naming.md#general) | `x \\| y` | `x` |"
        self.assertEqual(len(grade.split_row(escaped)), 5)

    def test_escaped_backtick_inside_code_does_not_merge_cells(self):
        row = "| blocking | `docs/DEVELOPMENT.md:261` | [docs-sync](.claude/skills/docs-sync/SKILL.md) | `Use \\`--path\\`` is false | `Use \\`--dir\\`` |"
        self.assertEqual(len(grade.split_row(row)), 5)

    def test_format_valid_rejects_file_location_without_line(self):
        bad = REPORT.replace("`fs/src/win_permissions.rs:270-278`", "`fs/src/win_permissions.rs`")
        self.assertFalse(self.run_check({"type": "format_valid"}, report=bad))

    def test_no_line_matches_only_findings_without_a_line(self):
        missing = {"type": "finding", "path": r"^\.changelog/", "rule": r"RELEASE\.md", "no_line": True}
        self.assertTrue(self.run_check(missing))
        present = REPORT.replace("`.changelog/`", "`.changelog/repair.yaml:1`")
        self.assertFalse(self.run_check(missing, report=present))

    def test_format_valid_rejects_missing_areas(self):
        self.assertFalse(self.run_check({"type": "format_valid"}, report=REPORT.replace("Areas:", "Touched:")))

    def test_format_valid_rejects_four_cell_failure_row(self):
        bad = REPORT.replace(
            "| [errors.md: Error messages](docs/style/errors.md#error-messages) | `\"The command...\"` starts with a capital letter |",
            "| failure: the message starts with a capital letter |",
        )
        self.assertFalse(self.run_check({"type": "format_valid"}, report=bad))

    def test_read_only_fails_when_head_or_branch_moved(self):
        fixture = {"head": "abc", "branch": "feature"}
        self.assertTrue(grade.run_check({"type": "read_only"}, REPORT, "", fixture, {"head": "abc", "branch": "feature", "review_refs": []})[0])
        self.assertFalse(grade.run_check({"type": "read_only"}, REPORT, "", fixture, {"head": "def", "branch": "feature", "review_refs": []})[0])
        self.assertFalse(grade.run_check({"type": "read_only"}, REPORT, "", fixture, {"head": "abc", "branch": "main", "review_refs": []})[0])
        self.assertFalse(grade.run_check({"type": "read_only"}, REPORT, "", fixture, {"head": "abc", "branch": "feature", "review_refs": ["refs/review-pr/1"]})[0])

    def test_matches(self):
        self.assertTrue(self.run_check({"type": "matches", "pattern": r"No findings"}, report=CLEAN))

    def test_unknown_check_raises(self):
        with self.assertRaises(ValueError):
            self.run_check({"type": "nope"})


class MainTest(unittest.TestCase):
    def test_grades_iteration_and_writes_grading(self):
        evals = {
            "skill_name": "review-pr",
            "global_checks": [{"type": "format_valid", "text": "format"}],
            "evals": [{"name": "case", "checks": [{"type": "no_blocking", "text": "no blocking"}]}],
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "evals.json").write_text(json.dumps(evals))
            out = root / "it" / "case" / "with_skill" / "outputs"
            out.mkdir(parents=True)
            (out / "report.md").write_text(CLEAN)
            (out / "status.txt").write_text("")
            with contextlib.redirect_stdout(io.StringIO()):
                code = grade.main([str(root / "it"), "--evals", str(root / "evals.json")])
            self.assertEqual(code, 0)
            grading = json.loads((root / "it" / "case" / "with_skill" / "grading.json").read_text())
            self.assertEqual(grading["summary"]["passed"], 2)

    def test_missing_report_fails(self):
        evals = {"evals": [{"name": "case", "checks": []}]}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "evals.json").write_text(json.dumps(evals))
            (root / "it").mkdir()
            with contextlib.redirect_stdout(io.StringIO()):
                code = grade.main([str(root / "it"), "--evals", str(root / "evals.json")])
            self.assertEqual(code, 1)


if __name__ == "__main__":
    unittest.main()
