#!/bin/bash
set -euo pipefail

#
# Elle consistency checker driver for InterchangeDB.
#
# Fetches the pinned elle-cli jar (supply-chain checksum verified), generates
# histories via #[ignore] test generators, runs the verdict matrix, and asserts
# every expected outcome — including the expected FAILs that prove checker teeth.
#

readonly ELLE_VERSION="0.1.11"
readonly ELLE_SHA256="9d3c72eaf3ccc4d0c7dc1da710264dee01f03af58c9fa177fec3f78ff5af1779"
readonly ELLE_URL="https://github.com/ligurio/elle-cli/releases/download/${ELLE_VERSION}/elle-cli-bin-${ELLE_VERSION}.zip"
readonly ELLE_DIR="target/elle"
readonly ELLE_JAR="${ELLE_DIR}/target/elle-cli-${ELLE_VERSION}-standalone.jar"
readonly HISTORIES_DIR="${ELLE_DIR}/histories"

# Every history the matrix must find (one explicit list) and the number of asserted
# verdicts it must produce. A run that asserts fewer or more is a failure, so a check
# that silently skipped its work cannot report success.
readonly EXPECTED_HISTORIES=(
  si-storm.json
  si-storm-btree-no-eviction-0.json
  si-storm-lsm-0.json
  rc-storm.json
  si-write-skew.json
  rc-lost-update.json
)
readonly EXPECTED_VERDICTS=11
ASSERTED_VERDICTS=0

# Colors for output (no-op on non-TTY).
readonly RED='\033[0;31m'
readonly GREEN='\033[0;32m'
readonly YELLOW='\033[1;33m'
readonly NC='\033[0m'

# Exit code for verdict mismatches.
VERDICT_FAIL=0

#
# Parse "java -version 2>&1" to extract major version.
# Jepsen (bundled in elle-cli) requires Java 21+.
#
check_java_version() {
  if ! command -v java &>/dev/null; then
    echo >&2 "Java not found. Install Java 21+ (elle-cli bundles Jepsen which requires it)."
    exit 1
  fi

  local version_output
  version_output=$(java -version 2>&1) || {
    echo >&2 "java -version failed."
    exit 1
  }

  # Extract major version: "openjdk version "21.0.1"" or "java version "1.8.0_201"".
  # sed, not grep -P: BSD grep on macOS has no PCRE, and this script must run there.
  local major_version
  major_version=$(echo "$version_output" | sed -n 's/.*version "\([0-9][0-9]*\).*/\1/p' | head -1)
  if [[ -z "$major_version" ]]; then
    echo >&2 "Could not parse java -version output: $version_output"
    exit 1
  fi

  if (( major_version < 21 )); then
    echo >&2 "Java $major_version found, but 21+ required (Jepsen needs it). Upgrade or set JAVA_HOME."
    exit 1
  fi

  echo "Java $major_version OK"
}

#
# Fetch elle-cli if missing, verifying supply-chain checksum.
# Uses shasum -a 256 if available, else sha256sum (both POSIX on macOS/Linux).
#
fetch_elle_cli() {
  if [[ -f "$ELLE_JAR" ]]; then
    echo "Using cached $ELLE_JAR"
    return 0
  fi

  echo "Fetching elle-cli $ELLE_VERSION..."
  mkdir -p "$ELLE_DIR"

  local zip_path="${ELLE_DIR}/elle-cli-bin-${ELLE_VERSION}.zip"
  local sha_tool

  # Choose available checksum tool (shasum preferred on macOS; sha256sum on Linux).
  if command -v shasum &>/dev/null; then
    sha_tool="shasum -a 256"
  elif command -v sha256sum &>/dev/null; then
    sha_tool="sha256sum"
  else
    echo >&2 "Neither shasum nor sha256sum found. Cannot verify checksum."
    exit 1
  fi

  # Fetch zip.
  if ! curl -fsSL "$ELLE_URL" -o "$zip_path"; then
    echo >&2 "Download failed: $ELLE_URL"
    exit 1
  fi

  # Verify checksum (supply-chain pin).
  local actual_sha
  actual_sha=$($sha_tool "$zip_path" | awk '{print $1}')
  if [[ "$actual_sha" != "$ELLE_SHA256" ]]; then
    echo >&2 "Checksum mismatch for $zip_path"
    echo >&2 "  Expected: $ELLE_SHA256"
    echo >&2 "  Got:      $actual_sha"
    echo >&2 "Supply-chain integrity check FAILED. Refusing to proceed."
    rm -f "$zip_path"
    exit 1
  fi

  # Unzip into target/elle/ (-o: overwrite, -q: quiet).
  if ! unzip -o -q "$zip_path" -d "$ELLE_DIR"; then
    echo >&2 "Unzip failed: $zip_path"
    exit 1
  fi

  echo "elle-cli installed to $ELLE_JAR"
}

#
# Generate histories by running #[ignore] elle_ test generators.
# Tests write to target/elle/histories/*.json.
#
generate_histories() {
  echo "Generating histories..."
  mkdir -p "$HISTORIES_DIR"
  # Stale histories from an earlier run must not satisfy this run's matrix.
  local name
  for name in "${EXPECTED_HISTORIES[@]}"; do
    rm -f "${HISTORIES_DIR}/${name}"
  done

  # Run all tests matching elle_ (both #[ignore] generators and any non-ignored tests).
  # The #[ignore] flag means they run only with --include-ignored.
  if ! cargo test --test it elle_ -- --include-ignored --nocapture; then
    # Remembered, not fatal here: the matrix then names every missing history before the exit.
    echo >&2 "Generation failed: a generator exited non-zero."
    VERDICT_FAIL=1
  fi

  echo "Histories written to $HISTORIES_DIR/"
}

#
# Run elle-cli on one history file with one consistency model.
# Returns the verdict (true/false/unknown).
#
run_elle_check() {
  local history_file="$1"
  local model="$2"

  if [[ ! -f "$history_file" ]]; then
    echo >&2 "History file not found: $history_file"
    exit 1
  fi

  # Invocation shape: java -jar <jar> -m list-append -f json -c <model> <file>
  # Output ends in true/false/unknown, preceded by filename and tab.
  # elle-cli exits NONZERO when the history is invalid — that is a verdict,
  # not a tool failure, so the exit code must not abort the script here.
  # -s 30000: cycle-search timeout in ms (default 1000 returns "unknown" on
  # our ~2500-txn storms; found during Q-39 prototyping).
  local output
  output=$(java -jar "$ELLE_JAR" -m list-append -f json -c "$model" -s 30000 "$history_file" 2>&1) || true

  # Extract the verdict from the line naming this history file (format:
  # "<file> \t <verdict>", padding spaces around the tab). Matching on the
  # filename — not blindly the last line — keeps stray Clojure/Jepsen log
  # lines on the merged stream from being misread as a verdict.
  local verdict
  verdict=$(echo "$output" | grep -F "$(basename "$history_file")" | tail -1 | awk '{print $NF}' | tr -d '[:space:]')
  case "$verdict" in
    true | false | unknown) ;;
    *)
      echo >&2 "Could not parse elle-cli output for $history_file ($model): $output"
      exit 1
      ;;
  esac

  echo "$verdict"
}

#
# Assert that a verdict matches the expected value.
# If mismatch, log it and set VERDICT_FAIL.
#
assert_verdict() {
  local history_file="$1"
  local model="$2"
  local expected="$3"
  local verdict="$4"

  ASSERTED_VERDICTS=$((ASSERTED_VERDICTS + 1))
  local status
  if [[ "$verdict" == "$expected" ]]; then
    status="${GREEN}PASS${NC}"
  else
    status="${RED}FAIL${NC}"
    VERDICT_FAIL=1
  fi

  printf "  %-35s %-25s %s (expected %s) %b\n" \
    "$(basename "$history_file")" "$model" "$verdict" "$expected" "$status"
}

#
# Check the verdict matrix: 6 histories × 3 models, with asserted outcomes.
#
check_verdict_matrix() {
  echo ""
  echo "=== Verdict Matrix ==="
  echo ""

  # A missing history is a failure, named here; its rows below are then skipped.
  local name
  for name in "${EXPECTED_HISTORIES[@]}"; do
    if [[ ! -f "${HISTORIES_DIR}/${name}" ]]; then
      echo >&2 "  FAIL: expected history missing: ${HISTORIES_DIR}/${name}"
      VERDICT_FAIL=1
    fi
  done

  # Print header.
  printf "%-35s %-25s %-10s %s\n" "History" "Model" "Verdict" "Expected"
  echo "---"

  #
  # si-storm.json and its two Q-37 discriminators: many random txns under SI. Conflicts are rare;
  # anomalies unlikely. Same workload and policy in all three, differing only in engine/pool:
  #   si-storm.json                     B-tree, pool=64 (baseline)
  #   si-storm-btree-no-eviction-0.json B-tree, pool=100000 (eviction cannot occur)
  #   si-storm-lsm-0.json               LSM (no buffer pool at all)
  # Asserted: true for RC and SI. Each discriminator must hold the same verdicts as the baseline,
  # so a regression of the Q-37 escape shows as a FAIL in the row that pins it to eviction (B-tree
  # only) or to a layer above the engine (all three). The "-0" is the default ELLE_RUN_ID the
  # generators use when this script runs them.
  # Serializable: print-only (write skew is probabilistic in random storms).
  #
  local file
  for file in "${HISTORIES_DIR}/si-storm.json" \
    "${HISTORIES_DIR}/si-storm-btree-no-eviction-0.json" \
    "${HISTORIES_DIR}/si-storm-lsm-0.json"; do
    if [[ -f "$file" ]]; then
      local v
      v=$(run_elle_check "$file" "read-committed")
      assert_verdict "$file" "read-committed" "true" "$v"

      v=$(run_elle_check "$file" "snapshot-isolation")
      assert_verdict "$file" "snapshot-isolation" "true" "$v"

      v=$(run_elle_check "$file" "serializable")
      printf "  %-35s %-25s %s (print-only: random storms may/may not show write skew)\n" \
        "$(basename "$file")" "serializable" "$v"
    else
      echo >&2 "  FAIL: $file not found"
      VERDICT_FAIL=1
    fi
  done

  #
  # rc-storm.json: Random txns under RC. Lost updates possible; write skew not observable.
  # Expected: true for RC (RCs allow lost updates), false for SI (SI disallows them).
  #
  file="${HISTORIES_DIR}/rc-storm.json"
  if [[ -f "$file" ]]; then
    local v
    v=$(run_elle_check "$file" "read-committed")
    assert_verdict "$file" "read-committed" "true" "$v"

    # Snapshot-isolation: print-only (lost updates are probabilistic).
    v=$(run_elle_check "$file" "snapshot-isolation")
    printf "  %-35s %-25s %s (print-only: lost updates are probabilistic)\n" \
      "$(basename "$file")" "snapshot-isolation" "$v"

    v=$(run_elle_check "$file" "serializable")
    printf "  %-35s %-25s %s (print-only)\n" \
      "$(basename "$file")" "serializable" "$v"
  else
    echo >&2 "  FAIL: $file not found"
    VERDICT_FAIL=1
  fi

  #
  # si-write-skew.json: Deterministic write-skew scenario (Hermitage style, 2 txns).
  # T1 reads k1 appends k2, T2 reads k2 appends k1, both commit.
  # Expected: true for SI (SI allows write skew), false for serializable (proof of checker teeth).
  #
  file="${HISTORIES_DIR}/si-write-skew.json"
  if [[ -f "$file" ]]; then
    local v

    v=$(run_elle_check "$file" "read-committed")
    printf "  %-35s %-25s %s (print-only)\n" \
      "$(basename "$file")" "read-committed" "$v"

    v=$(run_elle_check "$file" "snapshot-isolation")
    assert_verdict "$file" "snapshot-isolation" "true" "$v"

    v=$(run_elle_check "$file" "serializable")
    assert_verdict "$file" "serializable" "false" "$v"
  else
    echo >&2 "  FAIL: $file not found"
    VERDICT_FAIL=1
  fi

  #
  # rc-lost-update.json: Deterministic lost-update scenario (2 txns both read, both append).
  # Expected: true for RC (RC allows lost updates), false for SI (proof that SI disallows them).
  #
  file="${HISTORIES_DIR}/rc-lost-update.json"
  if [[ -f "$file" ]]; then
    local v
    v=$(run_elle_check "$file" "read-committed")
    assert_verdict "$file" "read-committed" "true" "$v"

    v=$(run_elle_check "$file" "snapshot-isolation")
    assert_verdict "$file" "snapshot-isolation" "false" "$v"

    v=$(run_elle_check "$file" "serializable")
    printf "  %-35s %-25s %s (print-only)\n" \
      "$(basename "$file")" "serializable" "$v"
  else
    echo >&2 "  FAIL: $file not found"
    VERDICT_FAIL=1
  fi

  echo ""
}

main() {
  echo "Elle Consistency Checker — InterchangeDB"
  echo ""

  check_java_version
  fetch_elle_cli
  generate_histories
  check_verdict_matrix

  if (( ASSERTED_VERDICTS != EXPECTED_VERDICTS )); then
    echo >&2 "Asserted ${ASSERTED_VERDICTS} verdicts, expected ${EXPECTED_VERDICTS}."
    VERDICT_FAIL=1
  fi

  if (( VERDICT_FAIL != 0 )); then
    echo "${RED}Some asserted verdicts FAILED.${NC}"
    exit 1
  else
    echo "${GREEN}All asserted verdicts PASSED.${NC}"
    exit 0
  fi
}

main "$@"
