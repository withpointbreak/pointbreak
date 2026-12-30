#!/usr/bin/env bash
# Decisions and API calls behind `.github/workflows/retry-unacquired-jobs.yml`.
#
#   retry-unacquired-runner-jobs.sh decide   read one run as JSON on stdin and
#                                            print {rerun, reason}; no network
#   retry-unacquired-runner-jobs.sh sweep    apply `decide` to recent failed CI
#                                            and Nightly runs in $REPO
#
# `sweep` only reports unless DRY_RUN=false. A run is retried only when every
# job that did not succeed was dropped by GitHub before a runner picked it up,
# so a real test failure is never retried and a flake is never hidden.
set -euo pipefail

# A run stops being retried after this many attempts.
MAX_ATTEMPTS=8
# The first retry is immediate; later ones wait, because capacity shortages
# usually outlast a back-to-back retry.
MIN_GAP_SECONDS=1800
WINDOW_HOURS=24

decide() {
  jq -c --argjson max "$MAX_ATTEMPTS" --argjson gap "$MIN_GAP_SECONDS" '
    def unacquired:
      .conclusion == "cancelled"
      and ((.runner_id // 0) == 0)
      and any(.annotations[]?; startswith("The job was not acquired by Runner of type hosted"));
    (.jobs | map(select(.conclusion | IN("success", "skipped", "neutral") | not))) as $bad
    | if .conclusion != "failure" then {rerun: false, reason: "run conclusion is \(.conclusion)"}
      elif ($bad | length) == 0 then {rerun: false, reason: "no failed jobs"}
      elif ($bad | all(unacquired)) | not then
        {rerun: false, reason: "real failure: \($bad | map(select(unacquired | not) | .name) | join(", "))"}
      elif .superseded then {rerun: false, reason: "a newer run exists for the same ref"}
      elif .attempt >= $max then {rerun: false, reason: "attempt limit of \($max) reached"}
      elif .attempt > 1 and ((.now | fromdate) - (.finishedAt | fromdate)) < $gap then
        {rerun: false, reason: "waiting before the next retry"}
      else {rerun: true, reason: "no runner picked up: \($bad | map(.name) | join(", "))"}
      end'
}

# run_input <run json> <all runs of the workflow in the window, json array>
run_input() {
  local run="$1" runs="$2" id jobs job_id annotations
  id="$(jq -r .id <<<"$run")"
  jobs="$(gh api "repos/${REPO}/actions/runs/${id}/jobs?filter=latest&per_page=100" \
    --jq '[.jobs[] | {id, name, conclusion, runner_id, annotations: []}]')"
  for job_id in $(jq -r '.[] | select(.conclusion == "cancelled" and (.runner_id // 0) == 0) | .id' <<<"$jobs"); do
    annotations="$(gh api "repos/${REPO}/check-runs/${job_id}/annotations" --jq '[.[].message]')"
    jobs="$(jq -c --argjson id "$job_id" --argjson a "$annotations" \
      'map(if .id == $id then .annotations = $a else . end)' <<<"$jobs")"
  done
  jq -cn --argjson run "$run" --argjson runs "$runs" --argjson jobs "$jobs" \
    --arg now "$(date -u +%Y-%m-%dT%H:%M:%SZ)" '{
      now: $now,
      attempt: $run.run_attempt,
      conclusion: $run.conclusion,
      finishedAt: $run.updated_at,
      superseded: any($runs[];
        .run_number > $run.run_number and .event == $run.event
        and .head_branch == $run.head_branch
        and .head_repository.id == $run.head_repository.id),
      jobs: $jobs
    }'
}

sweep() {
  local since workflow runs run id decision status=0
  since="$(date -u -d "${WINDOW_HOURS} hours ago" +%Y-%m-%dT%H:%M:%SZ)"
  for workflow in ci.yml nightly.yml; do
    runs="$(gh api -X GET "repos/${REPO}/actions/workflows/${workflow}/runs" \
      -f created=">=${since}" -f per_page=100 \
      --jq '[.workflow_runs[] | {id, run_number, run_attempt, event, head_branch,
        head_repository: {id: .head_repository.id}, status, conclusion, updated_at}]')"
    while IFS= read -r run; do
      [ -n "$run" ] || continue
      id="$(jq -r .id <<<"$run")"
      decision="$(run_input "$run" "$runs" | decide)"
      echo "${workflow} run ${id} attempt $(jq -r .run_attempt <<<"$run"): $(jq -r '"rerun=\(.rerun) (\(.reason))"' <<<"$decision")"
      if [ "$(jq -r .rerun <<<"$decision")" = true ] && [ "${DRY_RUN:-true}" = false ]; then
        gh api -X POST "repos/${REPO}/actions/runs/${id}/rerun-failed-jobs" >/dev/null || {
          echo "::error::could not rerun ${id}"
          status=1
        }
      fi
    done < <(jq -c '.[] | select(.status == "completed" and .conclusion == "failure")' <<<"$runs")
  done
  return "$status"
}

case "${1:-}" in
  decide) decide ;;
  sweep)
    : "${REPO:?set REPO to owner/name}"
    sweep
    ;;
  *)
    echo "usage: $0 decide|sweep" >&2
    exit 2
    ;;
esac
