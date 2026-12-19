#!/usr/bin/env bash
# Shows CI on main and open pull requests, or why one run failed.
# scripts/ci.sh status
# scripts/ci.sh failures <pull request number | run ID | branch>
set -euo pipefail

fail() {
  printf '%s\n' "$1" >&2
  exit 1
}

github_error() {
  gh auth status >/dev/null 2>&1 || fail 'GitHub sign-in failed. Run `gh auth login` and try again.'
  fail "$1"
}

status() {
  gh run list --workflow CI --branch main --limit 1 --json headSha,status,conclusion --jq '
    if length == 0 then "main  No CI runs yet."
    else .[0] | "main  \(.headSha[:7])  \(if .status == "completed" then .conclusion else .status end | ascii_upcase)"
    end' 2>/dev/null || github_error 'Could not read CI on main. Check your connection and repository access.'

  gh pr list --state open --limit 1000 \
    --json number,headRefOid,baseRefName,mergeStateStatus,statusCheckRollup,title --jq '
    def result: if (.conclusion // "") == "" then .state // .status else .conclusion end;
    def failed: any(.statusCheckRollup[]?; result == "FAILURE" or result == "ERROR" or result == "TIMED_OUT");
    sort_by((failed | not), .mergeStateStatus == "CLEAN", .number)[] |
    "#\(.number)  \(.headRefOid[:7])  \(.baseRefName)  \(.mergeStateStatus)  " +
    ([.statusCheckRollup[]? | "\(.name // .context)=\(result)"] | join(", ")) +
    "  " + .title[:60]' 2>/dev/null ||
    github_error 'Could not list pull requests. Check your connection and repository access.'
}

# Look up the head first. The last run on a branch can belong to an older commit.
find_run() {
  local ref=$1 head branch sha run
  local fields=databaseId,status,conclusion,url
  local summary='[.databaseId, (if .status == "completed" then .conclusion else .status end), .url] | @tsv'

  if [[ $ref =~ ^[0-9]+$ ]]; then
    if ! head=$(gh pr view "$ref" --json headRefName,headRefOid --jq '[.headRefName, .headRefOid] | @tsv' 2>/dev/null); then
      gh run view "$ref" --json "$fields" --jq "$summary" 2>/dev/null ||
        github_error "Could not find pull request or run $ref. Check the number and repository."
      return
    fi
    read -r branch sha <<< "$head"
  else
    branch=$ref
    sha=$(gh api "repos/{owner}/{repo}/branches/$branch" --jq '.commit.sha' 2>/dev/null) ||
      github_error 'Could not find that branch. Check its name and repository.'
  fi

  run=$(gh run list --workflow CI --branch="$branch" --commit "$sha" --limit 1 \
    --json "$fields" --jq ".[] | $summary" 2>/dev/null) ||
    github_error 'Could not list CI runs. Check your connection and repository access.'
  if [[ -z $run ]]; then
    echo "No CI run yet for ${sha:0:7}. Check again later." >&2
    return
  fi
  printf '%s\n' "$run"
}

# gh prefixes each line with the job and step, separated by tabs. Keep the last
# 30 lines of each failed step in case Cargo has no details to show.
explain() {
  LC_ALL=C awk -F '\t' -v run="$1" '
    function show(line) {
      if (++lines <= 150) print line
      else if (lines == 151) print "Output cut short. See the rest with `gh run view " run " --log-failed`."
    }
    function finish(    i) {
      if (!found)
        for (i = count > 30 ? count - 30 : 0; i < count; i++) show(last[i % 30])
    }
    $1 != job || $2 != step {
      finish()
      job = $1
      step = $2
      show(job " — " step)
      count = found = panic = location = setup = 0
    }
    {
      sub(/^[^\t]*\t[^\t]*\t/, "")
      sub(/^(\357\273\277)?[0-9]+-[0-9]+-[0-9]+T[0-9:.]+Z ?/, "")
      # gh can spell the escape byte as two printable characters.
      gsub(/(\033|\^\[)\[[0-9;]*[a-zA-Z]/, "")
      sub(/\r$/, "")
    }
    # The runner echoes the command and its environment before the step begins.
    /^##\[group\]Run / { setup = 1; next }
    setup && /^##\[endgroup\]/ { setup = 0; next }
    setup { next }
    { last[count++ % 30] = $0 }
    /^[[:space:]]*$/ { panic = 0; next }
    /panicked at / { panic = 1 }
    panic || /^test .* \.\.\. FAILED$/ { show($0); found = 1; next }
    /^error: test failed/ && found { next }
    /^error(\[|:)/ { show($0); found = location = 1; next }
    location && /^[[:space:]]*-->/ { show($0); location = 0; next }
    /^Diff in / {
      sub(/^Diff in /, "")
      sub(/:[0-9]+:$/, "")
      if (!seen[job, $0]++) show($0)
      found = 1
    }
    END {
      finish()
      if (!NR) show("No failed step logs are available. Open the run for details.")
    }'
}

failures() {
  local run id result url
  run=$(find_run "$1")
  if [[ -z $run ]]; then return; fi
  read -r id result url <<< "$run"
  case $result in
    failure|timed_out|startup_failure)
      gh run view "$id" --log-failed 2>/dev/null | explain "$id" ||
        github_error "Could not read the failed steps. Open the run at $url"
      echo "$url" ;;
    in_progress|queued|waiting|requested|pending)
      echo "CI is still running ($result). $url" ;;
    *) echo "CI did not fail ($result). $url" ;;
  esac
}

command -v gh >/dev/null || fail 'GitHub CLI is missing. Install `gh` and run `gh auth login`.'
case ${1:-} in
  status) status ;;
  failures)
    [[ -n ${2:-} ]] || fail 'Give a pull request number, run ID or branch. Try `make check/ci-failures PR=56`.'
    failures "$2" ;;
  *) fail 'Run `scripts/ci.sh status` or `scripts/ci.sh failures <pull request number | run ID | branch>`.' ;;
esac | sed -E '
  s/(gh[pousr]_|github_pat_)[a-zA-Z0-9_]+/***/g
  s/([Tt][Oo][Kk][Ee][Nn]|[Aa]uthorization)(\\?"?[[:space:]]*[=:] *).*/\1\2***/
  s/([Bb]earer +|--token +).*/\1***/'
