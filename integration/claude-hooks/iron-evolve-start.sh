#!/usr/bin/env bash
set -uo pipefail

dir="${IRON_EVOLVE_DIR:-$HOME/.claude/evolve}"
state="${XDG_STATE_HOME:-$HOME/.local/state}/iron"
stamp="$state/evolve-last-score"
day_minutes=1440

enabled() {
  [ "${IRON_EVOLVE:-1}" != "0" ] && [ ! -f "$dir/evolve.off" ] && [ -f "$dir/trials.json" ] && command -v jq >/dev/null 2>&1
}

find_iron() {
  [ -x "$HOME/.local/bin/iron" ] && { echo "$HOME/.local/bin/iron"; return 0; }
  command -v iron 2>/dev/null
}

scored_today() {
  [ -n "$(find "$stamp" -mmin -"$day_minutes" 2>/dev/null)" ]
}

score_once_a_day() {
  local iron="$1" decide=()
  [ -z "${IRON_REMOTE_HOST:-}" ] && decide=(--decide)
  exec 9>"$state/evolve-score.lock"
  flock -n 9 || return 0
  scored_today && return 0
  touch "$stamp"
  timeout 900 nice "$iron" evolve trial score "${decide[@]}"
}

main() {
  enabled || return 0
  local iron session
  iron="$(find_iron)" || return 0
  session="$(jq -r '.session_id // empty' 2>/dev/null)" || return 0
  [ -n "$session" ] || return 0
  timeout 2 "$iron" evolve trial inject --session "$session" 2>/dev/null
  mkdir -p "$state" 2>/dev/null || return 0
  scored_today && return 0
  ( score_once_a_day "$iron" ) >/dev/null 2>&1 </dev/null &
  disown 2>/dev/null || true
}

main
exit 0
