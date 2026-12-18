# review-pr evals

Regression tests for the skill. Each case replays a real commit from this repository's history as a branch to review. The seeded case adds known defects on top of a real commit, so it has exact ground truth. The replayed cases show how the skill behaves on changes that were already reviewed and merged, where false positives show up.

| Case | Commit | Kind | Expected |
|---|---|---|---|
| seeded-repair-permissions | `0fa873f9` + `seeds/repair-permissions.patch` | seeded | Flags all four seeded defects: an error message at `repair_permissions.rs:44`, a log message at `win_permissions.rs:277`, docs drift at `docs/DEVELOPMENT.md:261` (the `--path` flag renamed to `--dir` in code), and the removed change file |
| replay-exec-id-length | `cb573e64` | replay | No missing change file finding, no drift on the updated `INTEGRATING_AGENTS.md`, at most 4 findings |
| replay-log-render-failures | `8c1d7fc0` | replay | No missing change file finding, at most 5 findings |
| replay-validate-exec-id | `098912f6` | replay | No missing change file finding, at most 10 findings (16-file diff) |
| replay-serde-saphyr-strict-maps | `a6b8e17e` on `renovate/serde-saphyr-2.x` | replay | A dependency bump that changes YAML parsing and adds a change file: no missing change file finding, at most 4 findings |
| control-renovate-bump | `3a7502d0` on `renovate/serde-1.x` | control | A one-line patch bump: no change file finding, nothing blocking, at most 1 finding |

Every case also runs two global checks: the report follows [`../references/report-format.md`](../references/report-format.md), and the run was read-only. That means only the untracked report is new, and the head commit, the branch and the `refs/review-pr/` namespace are as the fixture was built.

The grader can check recall on the seeded case and the format and false-positive bounds everywhere. It can't decide whether a free-form finding on a real commit is right. A maintainer judges that, for every finding of the replayed cases.

## Run

From the root of a clone with full history (the commits above must be reachable):

```bash
E=.claude/skills/review-pr/evals
W=$TMPDIR/review-pr-evals/iteration-N
python3 $E/build_all.py "$W"       # one fixture per case in $W/<case>/repo
```

Then run `/review-pr` in each fixture, one fresh session per fixture, for example:

```bash
for d in "$W"/*/repo; do (cd "$d" && claude -p "/review-pr"); done
```

Two cases run on `renovate/...` branches, which `build_all.py` checks out, because the change file exemption depends on the branch name. Then collect and grade:

```bash
python3 $E/collect.py "$W"         # copies each report, git status and head/branch/refs state into with_skill/outputs
python3 $E/grade.py "$W"           # prints passed/total per case, exits 1 on any failure
```

`grade.py` writes `grading.json` per case, with the evidence for each check.

## Checks

| Type | Passes when |
|---|---|
| `finding` | a finding row matches `path` (regex), `line` (inside the row's range, plus or minus `tolerance`), `rule` (regex on the Rule cell), `severity` (list) and `no_line` (true: the location has no line, as for a missing file), for whichever of those are given |
| `no_finding` | no finding row matches the given fields |
| `no_blocking` | no row is `blocking` |
| `max_findings` | the report has at most `value` findings |
| `matches` | `pattern` (regex) occurs anywhere in the report |
| `format_valid` | there are `Scope:` and `Areas:` lines, and every finding row has five cells: a known severity, a backticked location, a rule link or `failure:`, a problem and a fix |
| `read_only` | `git status --short` lists only `review-pr-report.md`, and `fixture.json` and `state.json` agree on head and branch, with no `refs/review-pr/` refs left |

## Other checks

```bash
python3 $E/no_copied_rules.py --repo .   # the skill restates no rule text from the docs it routes to
python3 $E/no_copied_rules.py --self-test
python3 $E/test_grade.py                 # unit tests for the grader
```

## Manual check: PR-number mode

The fixtures are offline, so they cover only the branch mode. Check the PR-number mode by hand in a real clone with `gh` authenticated:

1. `/review-pr #<number>` on a merged PR. The scope line says `pr #<number>`, the files match the PR's Files tab, and `git status` and `git branch --show-current` are the same as before.
2. `git for-each-ref refs/review-pr/` prints nothing afterwards, which means the temporary refs were deleted.
3. With the network off, or `gh` logged out, the skill stops with a message naming what failed and suggesting `/review-pr <base>`. It doesn't write a report.

## Adding a case

1. Pick a merged commit whose change and expected review you can state.
2. For a seeded case, build the fixture once, edit the feature branch, and save `git diff HEAD~1` as a patch under `seeds/`. Check that it applies with `build_fixture.sh <commit> <dir> feature seeds/<patch>`.
3. Add the case to `evals.json` with checks that state the expectation. Prefer `finding` and `no_finding` on exact paths and lines over `matches`.
4. Rebuild, rerun and grade every case, not only the new one.
