---
name: review-pr
description: Reviews what a branch or pull request changes against this repository's written conventions (docs/style, CLAUDE.md, docs/RELEASE.md and the docs that describe the code) and writes a report where every finding has a severity, a file:line, the rule it breaks and a fix. Read-only. Use before opening a PR, when asked to review a branch or a PR, or to check a change against the code conventions. Invoke with /review-pr [base] or /review-pr #<number>.
argument-hint: "[base] | #<pr-number>"
---

# review-pr

Review the changes of one branch or pull request against the conventions this repository has written down, and report what breaks them. The conventions are the source of truth. This skill only says where to find them and how to apply them, so read them from the repository on every run, never from memory.

## Invocation

- `/review-pr`: the current branch against `origin/main` (or `main` when there's no `origin/main`).
- `/review-pr <base>`: the current branch against any branch or commit, for example a parent branch in a stack.
- `/review-pr #<number>` (or a bare number): a pull request on GitHub, against its own base branch. Needs the `gh` CLI and network access.

## Rules

- **Read-only.** Don't edit, create or delete tracked files. Don't stage, commit, push, switch branches, stash or comment. Don't write throwaway tests or scratch files in the repository. The only file you write is `review-pr-report.md` at the repository root, and it stays untracked. In PR mode, the two temporary refs from step 1 are the only other writes, and step 8 deletes them.
- **Read the head, not the working tree.** All code and docs under review are read at `<head>`: `git show <head>:<path>`, `git grep <pattern> <head> -- <paths>` and `git diff <base>...<head>`. That keeps line numbers on the head side of the diff and ignores uncommitted edits.
- **Changed lines only.** A finding sits on a line the change adds or modifies, on a doc line the change makes false, or, for the change file check (step 5), on the change file. A violation the change didn't touch is out of scope, even if it's next to the diff.
- **No finding without a source.** Every finding names a document and the heading that states the rule, or describes a concrete failure (`failure: ...`) when no document covers the case. Don't invent conventions. If you believe something is wrong but no document says so and you can't name what breaks, leave it out.
- **Link, don't restate.** In the report, link to the rule. Don't paraphrase it. Quote the offending code, not the guide.
- **Severity comes from the governing sentence.** If the sentence the finding relies on says *must*, *never* or *always*, or the problem would make a reader act wrongly or make CI fail, the finding is `blocking`. If it says *should*, *prefer*, *avoid* or *consider*, it's a `suggestion`. Wording that changes no meaning is a `nit`. When one sentence mixes modalities, use the modality of the clause that's broken. A finding that rests on your own judgment, not on a sentence that settles the case, is at most a `suggestion`.
- **Subagent output is a lead.** Verify every candidate yourself before it goes in the report (step 7).
- **No internal ticket keys** in anything you propose, as the root `CLAUDE.md` requires. Flag any that the change adds.

## Steps

### 1. Scope

- **Branch mode.**
  - The base is the argument. Without one, use `origin/main` when that ref exists, and `main` otherwise. A local `main` that's behind would pull other people's merged commits into the review, which is why `origin/main` comes first. Name the base ref you used in the scope line.
  - The head is `HEAD`. Run `git rev-parse --abbrev-ref HEAD`, `git log --oneline <base>..HEAD`, `git diff <base>...HEAD --name-status` and `git status --short`.
- **PR mode.**
  1. Pick the remote whose URL points at `newrelic/newrelic-agent-control` (`git remote -v`). In a fork that's usually `upstream`, not `origin`. Call it `<remote>`.
  2. Run `gh pr view <n> --repo newrelic/newrelic-agent-control --json number,title,body,labels,baseRefName,headRefName,headRefOid`.
  3. Run `git fetch <remote> +<baseRefName>:refs/review-pr/<n>-base +pull/<n>/head:refs/review-pr/<n>`. The base is `refs/review-pr/<n>-base` and the head is `refs/review-pr/<n>`. Don't check anything out. From here on, every way this run ends, including the stops below, deletes both refs with `git update-ref -d`.

  If `gh` is missing, isn't authenticated or can't reach GitHub, or no remote points at the repository, stop. Say which of those failed, and suggest checking the PR branch out and running `/review-pr <base>` instead.
- If the diff is empty, say "No changes against <base>" and stop without a report.
- Save the output of `git status --short`, because step 8 compares against it. If it shows uncommitted changes, say in the scope line that they weren't reviewed.
- Classify every changed file with [references/area-map.md](references/area-map.md). Out-of-scope files go to the Out of scope section with the map's reason.

### 2. Load the conventions

For every area that a changed file falls in, read the documents the area map lists, in full, at `<head>`. Always read the root `CLAUDE.md`. Each finding you raise later must point to a heading in one of these documents.

### 3. Check the changed code

For each in-scope file, read its hunks with `git diff <base>...<head> -U5 -- <file>`. For a new file, read the whole file with `git show <head>:<file>`. Check each added or modified line against the documents loaded for its area: error types and messages, log messages, fields, spans and levels, names, structure and visibility, types, tests and assertions, and comments. Also check the root `CLAUDE.md` rules for code.

When more than about 10 files are in scope, split the work across parallel `Explore` subagents, one per area or per group of files. Give each one the file list, the base and head, the paths of the documents to read, and the read-only rule, but not your reading of the rules. Tell each to return rows in the format of [references/report-format.md](references/report-format.md), quoting the governing sentence for each row so you can verify it.

### 4. Check docs drift

Follow steps 1 (Scope), 2 (Extract) and 3 (Verify) of the [`docs-sync` skill](../docs-sync/SKILL.md) in `diff` mode, with these changes so the review stays read-only and on the right tree:
- Use this review's base and head. Read files with `git show <head>:<path>` and search with `git grep <pattern> <head>`, not the working tree.
- In its Verify step, skip the throwaway test and the `git checkout`, and skip the external requests. Verify from the code at `<head>` only. A claim you can't settle that way goes to Dropped, not to a finding.
- Skip its steps 4 to 6: don't edit docs and don't write its report.

Include every code surface that [the area map](references/area-map.md#surfaces-that-docs-describe) lists for the files this change touches.

Turn each verified docs-sync row into a finding:
- **Location**: the doc line.
- **Rule**: a link to the `docs-sync` skill.
- **Problem**: the false claim, with `evidence:` and the code `path:line`.
- **Fix**: the corrected doc text.
- **Severity**: a docs-sync `misleading` row is `blocking`, `stale` is `suggestion`, and `typo` is `nit`.
- **Needs decision**: a docs-sync "Needs decision" item becomes a `suggestion` that states both options in Fix.

If docs-sync's scope step finds no doc impact, there are no drift findings.

### 5. Check the change file

Read the section of `docs/RELEASE.md` about change files, and `.changelog/TEMPLATE.yaml`. Use them to decide whether this change needs a change file and whether an exemption applies: the branch name in branch mode, or the labels and head branch in PR mode.
- **Missing.** It needs one and doesn't add one under `.changelog/` (other than the template). Raise a `blocking` finding at location `.changelog/`, with no line, because CI rejects the PR. Propose a file name, a `type` and a `message`.
- **Added.** Check it against the template and the allowed types. Before you question the `type`, search `CHANGELOG.md` at `<head>` for how the project filed similar changes, and read what the docs say about who the change affects (for example, which kinds of agent type definitions are supported for production use).
  - If the docs or that history settle it and the `type` contradicts them, it's `blocking`, because the type sets the release's version bump. Cite the sentence or the `CHANGELOG.md` line that settles it.
  - If whether the change is breaking is a judgment the docs don't settle, it's a `suggestion` that names both options and the precedent you found. It's for a maintainer to decide.
  - Other problems with the file are a `suggestion`: a message that doesn't describe what a user experiences in one line, or an internal ticket key in it. Don't check the file name. Existing change files use descriptive names, and a local branch name says nothing about the PR's.
- **Not needed but added.** It's a docs-only or test-only change with a change file: raise a `suggestion` citing the section that lists what to skip.

### 6. Check the verification

The root `CLAUDE.md` names what must run before work is done. In PR mode, compare it with the PR body. In branch mode, compare it with the commit messages. List each item that the PR or branch doesn't show under "Verification not shown", with why it applies, for example "clippy, because Rust files changed". Don't run builds or test suites yourself. Separately, if behavior changed and no test in the diff covers it, raise a finding citing `docs/style/testing.md`, or `failure:` with the untested case.

### 7. Verify and drop

For each candidate finding, before it goes in the report:
1. Read the exact line at `<head>` and confirm the line number and the quoted text. A missing change file has no line, so skip this.
2. Confirm the location is part of the change. That means `git diff <base>...<head> -- <file>` shows the line as added or modified. For a drift finding it means docs-sync's Verify step confirmed it, and for a change file finding it means step 5 raised it.
3. Open the cited document, find the sentence under the cited heading that supports the finding, and confirm it applies to this case. Set the severity from that sentence, or from step 4 or 5 where those set it.
4. Confirm the fix you propose itself follows the cited rule.

Drop any candidate that fails, has no location, or has neither a rule nor a concrete failure. Count the drops by reason. Merge duplicates: one finding per location and rule.

### 8. Report

Write `review-pr-report.md` in the format of [references/report-format.md](references/report-format.md). In PR mode, delete the two temporary refs. Then run `git status --short`. It must match the status from step 1 plus the untracked report. If it doesn't, say what changed.

Reply in chat with:
- the counts by severity
- each blocking finding as `path:line`, plus the rule's file name
- the report path

Don't paste the whole report.
