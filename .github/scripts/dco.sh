#!/usr/bin/env bash
# Fails if a commit in BASE..HEAD does not have a "Signed-off-by: Name <email>" trailer.
# Merge commits are skipped. Usage: dco.sh <base> <head>
set -euo pipefail

base=$1
head=$2
missing=0
for commit in $(git rev-list --no-merges "$base..$head"); do
  if ! git log -1 --format='%(trailers:key=Signed-off-by,valueonly)' "$commit" |
    grep -Eq '^.+ <[^<>@ ]+@[^<>@ ]+>$'; then
    # Only the hash: the subject is the contributor's text.
    echo "::error::commit ${commit:0:12} has no Signed-off-by line (git commit -s)"
    missing=1
  fi
done
if [ "$missing" -ne 0 ]; then
  echo "See CONTRIBUTING.md, \"Sign your commits (DCO)\"."
  exit 1
fi
echo "All commits are signed off."
