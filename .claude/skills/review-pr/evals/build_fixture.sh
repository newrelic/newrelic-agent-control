#!/usr/bin/env bash
# Builds an isolated repo that replays one commit as a branch to review.
#   main     = parent of <commit>, plus the current review-pr and docs-sync skills (without evals)
#   <branch> = code of <commit> (skills kept as in main), plus <seed-patch> when given
# The skills are installed in main so they are never part of the diff under review.
# Usage: build_fixture.sh <commit> <output-dir> [<branch> [<seed-patch>]]
#   Run inside the project repo, or set REVIEW_PR_REPO. <branch> defaults to "feature".
set -euo pipefail

commit=${1:?commit}
out=${2:?output dir}
branch=${3:-feature}
seed=${4:-}
repo=$(cd "${REVIEW_PR_REPO:-$(git rev-parse --show-toplevel)}" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
skill_src=$(dirname "$here")
docs_sync_src="$repo/.claude/skills/docs-sync"
if [ -n "$seed" ]; then
  seed=$(cd "$(dirname "$seed")" && pwd)/$(basename "$seed")
  [ -f "$seed" ] || { echo "seed patch not found: $seed" >&2; exit 1; }
fi
git_t() { git -c user.name=review-pr-eval -c user.email=eval@example.invalid -c commit.gpgsign=false "$@"; }

install_skills() {
  mkdir -p .claude/skills
  rm -rf .claude/skills/review-pr .claude/skills/docs-sync
  cp -R "$skill_src" .claude/skills/review-pr
  rm -rf .claude/skills/review-pr/evals
  if [ -d "$docs_sync_src" ]; then
    cp -R "$docs_sync_src" .claude/skills/docs-sync
    rm -rf .claude/skills/docs-sync/evals
  fi
}

# Only ever delete a directory this script built: it must be empty, missing, or carry the marker.
marker=.review-pr-fixture
if [ -e "$out" ] && [ -n "$(ls -A "$out" 2>/dev/null)" ] && [ ! -f "$out/$marker" ]; then
  echo "refusing to overwrite $out: not empty and not a review-pr fixture" >&2
  exit 1
fi
rm -rf "$out"
mkdir -p "$out"
cd "$out"
# No template: fixtures get no hooks, so nothing runs on commit and the build works in sandboxes
# that forbid writing .git/hooks.
git init -q -b main --template=
git -C "$repo" archive "$commit^" | tar -x
install_skills
touch "$marker"
mkdir -p .git/info
printf '%s\n' "$marker" > .git/info/exclude
git add -A
git_t commit -qm base

git checkout -q -b "$branch"
find . -mindepth 1 -maxdepth 1 ! -name .git ! -name .claude ! -name "$marker" -exec rm -rf {} +
git -C "$repo" archive "$commit" | tar -x --exclude='.claude/skills/review-pr' --exclude='.claude/skills/docs-sync'
install_skills
git add -A
git_t commit -qm "$(git -C "$repo" log -1 --format=%s "$commit")"

if [ -n "$seed" ]; then
  git apply --index "$seed"
  git_t commit -qm "seeded defects"
fi

# Fail loudly on a broken fixture: the branch must exist, sit on main, and change something.
git rev-parse --verify -q "refs/heads/$branch" >/dev/null || { echo "branch $branch was not created" >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "uncommitted changes left in $out" >&2; exit 1; }
stat=$(git diff --shortstat main..."$branch")
[ -n "$stat" ] || { echo "empty diff main...$branch in $out" >&2; exit 1; }
echo "built $out: main...$branch$stat"
