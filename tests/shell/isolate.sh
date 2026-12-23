#!/usr/bin/env bash
# isolate.sh — keep a shell suite out of the home of whoever runs it.
#
# The suites install shdeps, and an installation links man pages, completions,
# the Lua module and the CLI below $HOME, or below whatever the caller's
# SHDEPS_* and XDG_* settings name. A suite that forgets one of them would
# repoint the links of a real installation at a fixture that is then deleted.
#
# Source this before anything else that reads those settings, then call
# `_isolate_home ROOT` with a scratch directory that the suite removes.

_isolate_home() {
  local root="$1" name

  mkdir -p "$root/home" || return
  export HOME="$root/home"
  # A child shell would read its startup file and could set all of this again.
  unset BASH_ENV ENV
  unset XDG_BIN_HOME XDG_CACHE_HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME
  while IFS= read -r name; do
    case "$name" in
      # The one switch that a caller sets for a suite.
      SHDEPS_TEST_REQUIRE_FISH) ;;
      # Suites name the checkout under test like this before they come here.
      # Keep the value for them and hide it from the programs they start.
      SHDEPS_DIR) export -n SHDEPS_DIR ;;
      SHDEPS_*) unset "$name" ;;
    esac
  done < <(compgen -e)
}
