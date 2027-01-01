#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir "$work/stubs"
printf '#!/bin/sh\nexit 0\n' > "$work/stubs/cargo"
cp "$work/stubs/cargo" "$work/stubs/systemctl"
printf '#!/bin/sh\necho "built binary: $*"\n' > "$work/built"
chmod +x "$work/stubs/cargo" "$work/stubs/systemctl" "$work/built"

failures=0

check() {
  local name=$1 binary=$2 unit=$3
  shift 3
  local home="$work/$name" log="$work/$name.log" command

  mkdir -p "$home"
  if ! env -i HOME="$home" PATH="$work/stubs:$PATH" \
    make -C "$repo" install RELEASE="$work/built" "$@" > "$log" 2>&1; then
    cat "$log"
    echo "FAIL $name: make install failed"
    failures=$((failures + 1))
    return
  fi

  command=$(sed -n 's/^ExecStart=//p' "$unit")
  if [ "$command" != "$binary daemon" ]; then
    echo "FAIL $name: the unit starts '$command', expected '$binary daemon'"
    failures=$((failures + 1))
  elif [ "$("$binary" daemon)" != "built binary: daemon" ]; then
    echo "FAIL $name: $binary is not the binary that was built"
    failures=$((failures + 1))
  else
    echo "ok   $name: the unit starts $command"
  fi
}

check default \
  "$work/default/.local/bin/voice-dictation" \
  "$work/default/.config/systemd/user/voice-dictation.service"

check custom \
  "$work/prefix/bin/voice-dictation" \
  "$work/units/voice-dictation.service" \
  BINDIR="$work/prefix/bin" UNITDIR="$work/units"

exit "$((failures > 0))"
