# Report format

Write the review to `review-pr-report.md` at the repository root and leave it untracked. `evals/grade.py` parses this layout, so change both together.

````markdown
# Review: <head> against <base>

Scope: <branch|pr #N>, <N> commits, <M> files changed (<K> reviewed, <J> out of scope).
Areas: <areas from the area map that the change touches, comma-separated>.

## Blocking

| Sev | Location | Rule | Problem | Fix |
|---|---|---|---|---|
| blocking | `agent-control/src/cli/example.rs:44` | [errors.md: Error messages](docs/style/errors.md#error-messages) | `"Failed to parse."` breaks the case rule | `"failed to parse"` |
| blocking | `agent-control/tests/example.rs:12` | failure: the test calls a flag the command no longer accepts, so it fails | `.arg("--old-flag")` | `.arg("--new-flag")` |

## Suggestions

| Sev | Location | Rule | Problem | Fix |
|---|---|---|---|---|

## Nits

| Sev | Location | Rule | Problem | Fix |
|---|---|---|---|---|

## Verification not shown

- `<command>`: <why it applies to this change>

## Out of scope

- `<path>`: <reason>

## Counts

Findings: <b> blocking, <s> suggestion, <n> nit. Dropped: <d> (<reason: count>, ...).
````

Cell rules:

- Every finding row has exactly five cells, in this order.
- **Sev** is `blocking`, `suggestion` or `nit`, and matches the section the row is in.
- **Location** is backticked and repository-relative, on the head side of the diff: `path:line` or `path:start-end`. A finding about a whole file, such as its name, points at its first line (`path:1`). Only a file the change should add but doesn't has no line: its location is the directory it belongs in, ending in `/` (`.changelog/`).
- **Rule** is a link to the repository file and the heading that states the rule (GitHub heading slug as the anchor). When no document covers the case, it's `failure:` plus one sentence naming what breaks. Either way, the description of the problem goes in Problem, not here. For a docs drift finding, the rule is the `docs-sync` skill link.
- **Problem** quotes the offending text in backticks. A drift finding adds `evidence: \`<code path>:<line>\`` for the code that makes the doc false.
- **Fix** is the concrete change: the corrected text, the file to add, or the doc line to rewrite.
- A `|` inside a cell is always written as `\|`, inside backticks too, because GitHub splits table cells on every unescaped pipe.

Section rules:

- The `Scope:` and `Areas:` lines are always there.
- With no findings at all, write `No findings.` after the `Areas:` line and leave out the three severity sections.
- Leave out any other section that would be empty, except Counts.
