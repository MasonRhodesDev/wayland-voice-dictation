#!/usr/bin/env bash
set -euo pipefail
usage="usage: $0 <directory with the voice-dictation binary> <format-tables|monitor-returns|monitor-flaps>"
bin=$(realpath "${1:?$usage}")
scenario=${2:?$usage}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
image=${IMAGE:-voice-dictation-hyprland}
render_node=${RENDER_NODE:-/dev/dri/renderD128}
out=$(realpath -m "${OUT:-target/hyprland/$scenario}")

mkdir -p "$out"
docker image inspect "$image" > /dev/null 2>&1 || docker build -t "$image" "$here"
read -ra docker_args <<< "${DOCKER_ARGS:-}"
timeout 110 docker run --rm --init --memory 3g --memory-swap 3g "${docker_args[@]}" \
  --device "$render_node" -e RENDER_NODE="$render_node" \
  -v "$here:/tests:ro" -v "$bin:/bin-under-test:ro" -v "$out:/out" \
  "$image" bash "/tests/$scenario.sh"
