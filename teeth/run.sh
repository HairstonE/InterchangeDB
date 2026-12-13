#!/usr/bin/env bash
# Plants one known bug (teeth/patches/<id>.patch), runs its guard, restores
# the tree. Exit 0 means the guard FAILED, i.e. the bug was caught.
# The watchdog wins: if timeout returns 124 the result is HANG (exit 3), even if a completion
# record exists with another status. Exception: a completion record that itself holds 124 means
# the guard returned 124 before the deadline: did not run (exit 2). timeout returning 137 without
# a completion record: did not run (exit 2), because a KILL from the operating system looks the
# same; both are red, neither counts as caught.
# Otherwise the guard's recorded status decides (first row that matches wins):
#   guard exit status 0 ................................ exit 1  NOT caught
#   exit status exactly 101, and the last `test result: `
#     line is `test result: FAILED.`, and no Cargo signal
#     line, and no `error: could not compile` / `error[E` . exit 0  caught
#   anything else (build error, signal, inner timeout) ... exit 2  did not run
# Needs GNU coreutils `timeout`. Guards must not use `exec`: the completion record needs the wrapping shell to survive.
# Every setup failure (no patch, no guard, dirty tree, patch does not apply or compile, mktemp)
# also exits 2, never 1: the nightly reads 1 as "NOT caught".
set -euo pipefail
trap 'echo "teeth/run.sh: setup command failed at line $LINENO" >&2; exit 2' ERR
command -v timeout >/dev/null || { echo "teeth/run.sh needs GNU timeout" >&2; exit 2; }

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

git apply "$patch" || { echo "$id patch does not apply" >&2; exit 2; }
trap 'git apply -R "$patch"' EXIT # Replaced below once the log and watchdog exist.

# Build outside the timeout: a patched rebuild alone can take minutes.
bash -c "$guard --no-run" || { echo "$id patch does not compile" >&2; exit 2; }
start="$(date +%s)"
limit="$(awk -F"\t" -v id="$id" '$1 == id { print ($3 == "" ? 300 : $3) }' teeth/guards.tsv)"
log="$(mktemp)" || { echo "$id setup failed: mktemp" >&2; exit 2; }
done_file="$(mktemp -u)" || { echo "$id setup failed: mktemp" >&2; exit 2; }
trap 'git apply -R "$patch"; rm -f "$log" "$done_file" || true' EXIT
# `timeout` runs the guard in its own process group and escalates to KILL itself. The guard's own
# status is written to $done_file only if the guard finished by itself, which is the proof that
# an exit of 124 or 137 came from the guard and not from our timeout.
trap - ERR
set +e
# The child ignores BASH_ENV/ENV, and the record is written by a form `set -e` cannot skip.
timeout -k 10 "$limit" env -u BASH_ENV -u ENV bash --noprofile --norc -c \
  'status=0; { '"$guard"'
  } || status=$?; echo "$status" > "$1"' _ "$done_file" >"$log" 2>&1
timeout_status=$?
set -e
trap 'echo "teeth/run.sh: command failed at line $LINENO" >&2; exit 2' ERR
cat "$log"
elapsed="$(( $(date +%s) - start ))"
# Decision order is in the header comment: the watchdog (timeout 124) first, then the record.
recorded=""
[[ ! -e "$done_file" ]] || recorded="$(cat "$done_file")"
if [[ "$timeout_status" -eq 124 && "$recorded" != "124" ]]; then
  [[ -z "$recorded" ]] || echo "$id completion record: $recorded (the watchdog wins)" >&2
  echo "$id HANG: guard exceeded ${limit}s (${elapsed}s)"
  exit 3
fi
if [[ -z "$recorded" ]]; then
  echo "$id guard did not run: no completion record, timeout exit $timeout_status (${elapsed}s)" >&2
  exit 2
fi
status="$recorded"
if [[ "$status" -eq 0 ]]; then
  echo "$id NOT caught: guard stayed green (${elapsed}s)"
  exit 1
fi
last_summary="$(grep -aE '^test result: ' "$log" | tail -1 || true)"
if [[ "$status" -eq 101 && "$last_summary" == "test result: FAILED."* ]] \
  && ! grep -aEq "^[[:space:]]*process didn't exit successfully: .*\(signal: [0-9]+" "$log" \
  && ! grep -aEq '^error(: could not compile|\[E)' "$log"; then
  echo "$id caught: guard went red (${elapsed}s)"
  exit 0
fi
echo "$id guard did not run: exit $status without a clean libtest failure (${elapsed}s)" >&2
exit 2
