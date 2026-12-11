#!/usr/bin/env bash
# Decides which CI jobs a change needs, from the classes of
# .github/ci-paths.txt (the file says how a path gets its class).
#
# Usage (from anywhere in the repository):
#   scripts/ci-changes.sh [--draft] [--all]  < NUL-separated paths
#       prints `<job>=true|false` for web, lint, test_linux, journal_corpus,
#       crates, msrv, test_macos and prose, then `draft_skipped_macos=true`
#       when the draft rule left out a macOS leg the change wanted (else
#       `false`), then `class=<classes>`. --all ignores stdin and runs the
#       class `full`; --draft leaves test_macos out.
#   scripts/ci-changes.sh explain  < NUL-separated paths
#       prints `<class> TAB <rule> TAB <path> NUL` per path; the rule is `-`
#       when no rule names the path.
#   scripts/ci-changes.sh workflow <output file>
#       what the `changes` job of ci.yml runs, reading its environment
#       (EVENT, BASE_REF, DRAFT, PR, REPO, GH_TOKEN): appends the lines
#       above to the output file ($GITHUB_OUTPUT) and prints them.
#
# Fails closed: when the classification cannot be made (an unreadable rules
# file, a bad rule, a failed read, a merge commit that is not checked out)
# it prints the jobs of `full` (every job but prose, whose lint test-linux
# runs) `true`, test_macos included even on a draft, `class=full` and
# `error=<why>`, and exits 0, so CI runs everything. An unknown path and an
# empty change are `full` too.
#
# The classification applies only to a pull request into `main`. One into
# any other branch (BASE_REF not exactly `main`, or empty) runs the class
# `full`: its diff against that branch says nothing about what `main` would
# get, and the checks it leaves on the head commit count for a pull request
# of the same head into `main` too.
#
# A draft leaves the macOS leg out only when the GitHub API says the pull
# request is a draft now: the event's own flag is not enough (a re-run
# replays the payload of the draft it was), and an API that does not answer
# means not a draft. A run that left the macOS leg out says so in
# `draft_skipped_macos`, and the required `build-and-test` then fails, so a
# draft's run never satisfies the ruleset.
#
# Nothing an earlier run printed is read: the decision rests on the
# checked-out merge commit, the event and the API's draft flag alone.
#
# Needs bash 4 (associative arrays) and GNU timeout, so it runs only on the
# Linux runner of the `changes` job and in Linux tests; it is not meant to
# run on macOS.
set -uo pipefail
# Bytes, not the locale's collation, wherever a pattern compares characters.
export LC_ALL=C
# No pathname expansion: words split from rules and lists are data.
set -f

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
rules_file=${CI_PATHS_FILE:-$root/.github/ci-paths.txt}

JOBS=(web lint test_linux journal_corpus crates msrv test_macos prose)
# What runs when nothing can be classified: the jobs of `full`.
FULL_JOBS=(web lint test_linux journal_corpus crates msrv test_macos)

patterns=()
pattern_classes=()
declare -A class_jobs=()

die() {
  echo "$*" >&2
  return 1
}

load_rules() {
  local line first second rest job known
  [ -r "$rules_file" ] || die "cannot read $rules_file" || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in '' | '#'*) continue ;; esac
    read -r first second rest <<<"$line"
    [ -n "$second" ] || die "rule without a class: $line" || return 1
    if [ "$first" = jobs ]; then
      [ -n "$rest" ] || die "class $second names no job" || return 1
      for job in $rest; do
        known=0
        for k in "${JOBS[@]}"; do [ "$k" = "$job" ] && known=1; done
        [ "$known" = 1 ] || die "unknown job $job in: $line" || return 1
      done
      class_jobs[$second]=$rest
    else
      [ -z "$rest" ] || die "a pattern takes one class: $line" || return 1
      # Only `*` and `?` are special: a bracket expression or an escape
      # would need the copy of this matcher in ci_paths_test to read them
      # as bash does.
      case "$first" in
        *'['* | *'\'*) die "a pattern may not hold [ or \\: $line" || return 1 ;;
      esac
      patterns+=("$first")
      pattern_classes+=("$second")
    fi
  done <"$rules_file"
  [ -n "${class_jobs[full]:-}" ] || die "no jobs line for the class full" || return 1
  local c
  for c in "${pattern_classes[@]}"; do
    [ -n "${class_jobs[$c]:-}" ] || die "class $c has no jobs line" || return 1
  done
}

# Sets `matched` to the index of the rule that takes $1, or -1. No subshell:
# a run over every tracked path calls it thousands of times.
matched=-1
match_rule() {
  local path=$1 i p slashes_p slashes_path
  slashes_path=${path//[^\/]/}
  matched=-1
  for i in "${!patterns[@]}"; do
    p=${patterns[$i]}
    if [[ $p == */ ]]; then
      if [[ $path == "$p"* ]]; then
        matched=$i
        return
      fi
    else
      slashes_p=${p//[^\/]/}
      # shellcheck disable=SC2053 # the pattern is a glob on purpose
      if [ "${#slashes_p}" = "${#slashes_path}" ] && [[ $path == $p ]]; then
        matched=$i
        return
      fi
    fi
  done
}

# Sets `class` to the class of $1.
class_of() {
  match_rule "$1"
  if [ "$matched" = -1 ]; then class=full; else class=${pattern_classes[$matched]}; fi
}

# The fail-closed answer: the jobs of `full`, the macOS leg included.
print_full() {
  local job on
  for job in "${JOBS[@]}"; do
    on=false
    for k in "${FULL_JOBS[@]}"; do [ "$k" = "$job" ] && on=true; done
    echo "$job=$on"
  done
  echo "draft_skipped_macos=false"
  echo "class=full"
}

# Reads NUL-separated paths from stdin and prints the job lines.
classify() {
  local path class job n=0 skipped=false
  declare -A want=() seen=()
  local classes=()
  if [ "$all" = 1 ]; then
    classes=(full)
  else
    while IFS= read -r -d '' path || [ -n "$path" ]; do
      [ -n "$path" ] || continue
      n=$((n + 1))
      class_of "$path"
      if [ -z "${seen[$class]:-}" ]; then
        seen[$class]=1
        classes+=("$class")
      fi
    done
    [ "$n" -gt 0 ] || classes=(full)
  fi
  for class in "${classes[@]}"; do
    for job in ${class_jobs[$class]}; do want[$job]=1; done
  done
  # test-linux runs the prose lint with the whole suite.
  [ -n "${want[test_linux]:-}" ] && unset 'want[prose]'
  if [ "$draft" = 1 ] && [ -n "${want[test_macos]:-}" ]; then
    unset 'want[test_macos]'
    skipped=true
  fi
  for job in "${JOBS[@]}"; do
    if [ -n "${want[$job]:-}" ]; then echo "$job=true"; else echo "$job=false"; fi
  done
  echo "draft_skipped_macos=$skipped"
  echo "class=$(printf '%s\n' "${classes[@]}" | sort | tr '\n' ' ' | sed 's/ $//')"
}

cmd_classify() {
  local out
  if load_rules && out=$(classify); then
    printf '%s\n' "$out"
  else
    print_full
    echo "error=the change could not be classified; every job runs"
  fi
}

cmd_explain() {
  load_rules || return 1
  local path
  while IFS= read -r -d '' path || [ -n "$path" ]; do
    [ -n "$path" ] || continue
    match_rule "$path"
    if [ "$matched" = -1 ]; then
      printf 'full\t-\t%s\0' "$path"
    else
      printf '%s\t%s\t%s\0' "${pattern_classes[$matched]}" "${patterns[$matched]}" "$path"
    fi
  done
}

# Prints 1 when the GitHub API says pull request $PR of $REPO is a draft
# now, else 0, with one log line on stderr. Any failure is not a draft.
live_draft() {
  local answer
  if ! [[ ${PR:-} =~ ^[1-9][0-9]{0,9}$ ]] || ! [[ ${REPO:-} =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]]; then
    echo "draft: the pull request is not named; it counts as ready" >&2
    echo 0
    return
  fi
  if answer=$(timeout 20 gh api "repos/$REPO/pulls/$PR" --jq .draft 2>/dev/null) &&
    [ "$answer" = true ]; then
    echo "draft: the API says the pull request is a draft; the macOS tests do not run" >&2
    echo 1
  else
    echo "draft: the API did not confirm a draft; it counts as ready" >&2
    echo 0
  fi
}

cmd_workflow() {
  local output=${1:-}
  [ -n "$output" ] || {
    echo "usage: scripts/ci-changes.sh workflow <output file>" >&2
    return 2
  }
  local event=${EVENT:-} out="" merge base changed=""
  draft=0
  all=0
  if [ "$event" != pull_request ]; then
    all=1
    out=$(cmd_classify)
  elif [ "${BASE_REF:-}" != main ]; then
    echo "base: the pull request does not target main; every job runs" >&2
    all=1
    [ "${DRAFT:-}" = true ] && draft=$(live_draft)
    out=$(cmd_classify)
  elif ! merge=$(git rev-parse --verify --quiet 'HEAD^{commit}') ||
    ! base=$(git rev-parse --verify --quiet 'HEAD^1^{commit}') ||
    ! git rev-parse --verify --quiet 'HEAD^2^{commit}' >/dev/null; then
    out=$(print_full)
    out+=$'\n'"error=the merge commit of the pull request is not checked out; every job runs"
  elif ! changed=$(mktemp) ||
    ! git diff --no-renames --name-only -z "$base" "$merge" >"$changed"; then
    out=$(print_full)
    out+=$'\n'"error=the diff of the pull request does not read; every job runs"
  else
    [ "${DRAFT:-}" = true ] && draft=$(live_draft)
    out=$(cmd_classify <"$changed")
  fi
  [ -n "$changed" ] && rm -f "$changed"
  [ -n "$out" ] || {
    out=$(print_full)
    out+=$'\n'"error=the classification printed nothing; every job runs"
  }
  echo "$out" | sed 's/^/  /'
  printf '%s\n' "$out" >>"$output"
}

draft=0
all=0
case "${1:-}" in
  explain) cmd_explain ;;
  workflow)
    shift
    cmd_workflow "$@"
    ;;
  *)
    while [ $# -gt 0 ]; do
      case "$1" in
        --draft) draft=1 ;;
        --all) all=1 ;;
        *)
          echo "usage: scripts/ci-changes.sh [--draft] [--all] | explain | workflow <output file>" >&2
          exit 2
          ;;
      esac
      shift
    done
    cmd_classify
    ;;
esac
