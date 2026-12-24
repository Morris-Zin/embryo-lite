#!/usr/bin/env bash
# Says whether a tidy-up is due and which files are free. Changes nothing.
#
#   bash .claude/skills/tidy/due.sh [commit]
#
# The commit is where the last tidy-up looked. Without it, the last one written down in `main`.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
every=${TIDY_EVERY:-5}

git fetch --quiet --prune origin
since=${1:-$(git log origin/main -1 --format='%(trailers:key=Tidied-Through,valueonly)' --grep='^Tidied-Through: ')}
since=${since:-$(git rev-list --max-parents=0 origin/main | tail -1)}
merged=$(git rev-list --count --first-parent "$since..origin/main")

echo "main is at $(git rev-parse origin/main)"
echo "$merged merged since $(git rev-parse --short "$since"), a tidy-up is due at $every"
if [ "$merged" -lt "$every" ]; then
  echo "not due"
  exit 0
fi
echo "due"

# Whatever someone is still working on. Old branches that nobody finished do not count.
mine="origin/$(git branch --show-current)"
busy=$(git for-each-ref --format='%(refname:short) %(committerdate:unix)' refs/remotes/origin |
  while read -r branch when; do
    case $branch in origin | origin/HEAD | origin/main | "$mine") continue ;; esac
    if [ "$when" -gt $(($(date +%s) - 7 * 86400)) ]; then
      git diff --name-only "origin/main...$branch"
    fi
  done | sort -u)

echo
echo "taken, leave alone:"
echo "${busy:-none}"
echo
echo "free, and changed most since then:"
git log --first-parent -m --format= --name-only "$since..origin/main" | sort | uniq -c | sort -rn |
  while read -r times file; do
    if [ -e "$file" ] && ! grep -qxF -- "$file" <<<"$busy"; then echo "$times $file"; fi
  done
