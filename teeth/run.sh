#!/usr/bin/env bash
# Plants one known bug (teeth/patches/<id>.patch), runs its guard, restores
# the tree. Exit 0 means the guard FAILED, i.e. the bug was caught.
set -euo pipefail

id="${1:?usage: teeth/run.sh Q-NN}"
root="$(git rev-parse --show-toplevel)"
cd "$root"

patch="teeth/patches/${id}.patch"
[[ -f "$patch" ]] || { echo "no patch for $id" >&2; exit 2; }
guard="$(awk -F'\t' -v id="$id" '$1 == id { print $2 }' teeth/guards.tsv)"
guard="${GUARD:-$guard}" # optional override, to try a second guard
[[ -n "$guard" ]] || { echo "no guard for $id" >&2; exit 2; }

# A dirty tree would make the restore step unsafe.
if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
  echo "tree is dirty; commit or discard first" >&2
  exit 2
fi

git apply "$patch"
trap 'git apply -R "$patch"' EXIT

# Build outside the timeout: a patched rebuild alone can take minutes.
bash -c "$guard --no-run" || { echo "$id patch does not compile" >&2; exit 2; }
start="$(date +%s)"
limit="$(awk -F"\t" -v id="$id" '$1 == id { print ($3 == "" ? 300 : $3) }' teeth/guards.tsv)"
status=0
timeout -k 10 "$limit" bash -c "$guard" || status=$?
elapsed="$(( $(date +%s) - start ))"
if [[ "$status" -eq 124 ]]; then
  echo "$id HANG: guard exceeded ${limit}s (${elapsed}s)"
  exit 3
fi
if [[ "$status" -ne 0 ]]; then
  echo "$id caught: guard went red (${elapsed}s)"
  exit 0
fi
echo "$id NOT caught: guard stayed green (${elapsed}s)"
exit 1
