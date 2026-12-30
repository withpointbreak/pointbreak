#!/usr/bin/env bash
# Behavioral tests for the `decide` half of `retry-unacquired-runner-jobs.sh`.
# Hermetic: no network, no files written. Run through `just workflow-lint`.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
retry="$script_dir/retry-unacquired-runner-jobs.sh"
failures=0

ok='{"name":"test (ubuntu-latest)","conclusion":"success","runner_id":7,"annotations":[]}'
skipped='{"name":"web check","conclusion":"skipped","runner_id":0,"annotations":[]}'
dropped='{"name":"test (macos-latest)","conclusion":"cancelled","runner_id":0,"annotations":["The job was not acquired by Runner of type hosted even after multiple attempts"]}'
failed='{"name":"test (windows-latest 1/3)","conclusion":"failure","runner_id":8,"annotations":["Process completed with exit code 1."]}'
cancelled='{"name":"test (macos-latest)","conclusion":"cancelled","runner_id":0,"annotations":["The run was canceled by @someone."]}'

# expect <name> <true|false> <reason fragment> <jobs json> [overrides json]
expect() {
  local name="$1" want="$2" fragment="$3" jobs="$4" overrides="${5:-{\}}" output
  output="$(jq -cn --argjson jobs "$jobs" --argjson o "$overrides" \
    '{now: "2026-12-29T16:00:00Z", finishedAt: "2026-12-29T15:55:00Z", attempt: 1,
      conclusion: "failure", superseded: false, jobs: $jobs} + $o' | "$retry" decide)"
  if jq -e --argjson want "$want" --arg f "$fragment" \
    '.rerun == $want and (.reason | contains($f))' <<<"$output" >/dev/null; then
    echo "ok   $name"
  else
    echo "FAIL $name: $output" >&2
    failures=$((failures + 1))
  fi
}

expect "dropped job is retried at once" true "test (macos-latest)" "[$ok,$skipped,$dropped]"
expect "real failure is not retried" false "real failure" "[$ok,$failed]"
expect "real failure beside a dropped job is not retried" false "windows-latest 1/3" "[$dropped,$failed]"
expect "job a person cancelled is not retried" false "real failure" "[$ok,$cancelled]"
expect "cancelled run is not retried" false "cancelled" "[$dropped]" '{"conclusion":"cancelled"}'
expect "superseded run is not retried" false "newer run" "[$dropped]" '{"superseded":true}'
expect "second retry waits" false "waiting" "[$dropped]" '{"attempt":2}'
expect "second retry runs after the gap" true "no runner" "[$dropped]" \
  '{"attempt":2,"finishedAt":"2026-12-29T15:30:00Z"}'
expect "retries stop at the limit" false "limit" "[$dropped]" \
  '{"attempt":8,"finishedAt":"2026-12-29T12:00:00Z"}'

if [ "$failures" -gt 0 ]; then
  echo "$failures retry-unacquired-runner-jobs case(s) failed" >&2
  exit 1
fi
