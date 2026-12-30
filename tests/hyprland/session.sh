export XDG_RUNTIME_DIR=/run/user/0
mkdir -p -m 700 $XDG_RUNTIME_DIR
echo 'hl.monitor({ output = "", mode = "1280x720@60", position = "auto-right", scale = "1" })' > /tmp/hyprland.lua

die() { echo "FAIL: $*"; save_logs; hyprctl layers -j > /out/layers.json; ps -eo pid,ppid,etimes,args > /out/processes.txt; exit 1; }
save_logs() { cp /tmp/*.log $XDG_RUNTIME_DIR/hypr/*/hyprland.log /out/ 2>/dev/null; }

wait_for_socket() {
  for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/$1" ] && return; sleep 0.1; done
  die "no compositor on $1"
}

WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=gles2 WLR_RENDER_DRM_DEVICE=$RENDER_NODE \
  LD_PRELOAD=/usr/lib/xdg_shell_version.so sway -c /dev/null > /tmp/sway.log 2>&1 &
wait_for_socket wayland-1
WAYLAND_DISPLAY=wayland-1 Hyprland --i-am-really-stupid -c /tmp/hyprland.lua > /tmp/hyprland-start.log 2>&1 &
wait_for_socket wayland-2
sleep 1
export WAYLAND_DISPLAY=wayland-2
export HYPRLAND_INSTANCE_SIGNATURE=$(basename $XDG_RUNTIME_DIR/hypr/*/)

add_monitor() { hyprctl output create headless $1 > /dev/null; }
remove_monitor() { hyprctl output remove $1 > /dev/null; }
screens() {
  hyprctl dispatch "hl.dsp.dpms(\"$1\")" > /dev/null
  SWAYSOCK=$(echo $XDG_RUNTIME_DIR/sway-ipc.*) swaymsg -q output HEADLESS-1 power $1 || die "sway cannot switch its output"
  sleep 1
}

wait_for_surfaces() {
  for _ in $(seq 60); do
    overlay_surfaces $2
    [ "$SURFACES" = "$1" ] && return
    sleep 0.5
  done
  die "$SURFACES overlay surfaces on ${2:-all monitors}, expected $1"
}

start_daemon() {
  RUST_LOG=info dbus-run-session -- /bin-under-test/voice-dictation daemon > /tmp/daemon.log 2>&1 &
  for _ in $(seq 60); do PID=$(pgrep -o -x voice-dictation) && break; sleep 0.5; done
  [ -n "$PID" ] || die "the daemon did not start"
  wait_for_surfaces $(hyprctl monitors -j | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))')
  sleep 4
}

overlay_surfaces() {
  SURFACES=$(hyprctl layers -j | python3 -c 'import json, sys
layers = json.load(sys.stdin)
wanted = sys.argv[2:] or list(layers)
print(sum(l["pid"] == int(sys.argv[1]) for m in wanted if m in layers for v in layers[m]["levels"].values() for l in v))' $PID $1)
}

leaked_files() { ls -l /proc/$PID/fd | grep -c '/dev/shm.*deleted'; }

report() {
  [ "$(pgrep -o -x voice-dictation)" = "$PID" ] || die "$1: the daemon with pid $PID is gone"
  overlay_surfaces
  echo "$1: pid $PID, $SURFACES overlay surfaces, $(leaked_files) deleted /dev/shm files, $(ls /proc/$PID/fd | wc -l) open files, $(awk '/VmRSS/{print $2}' /proc/$PID/status) kB"
}

pass() { save_logs; echo "PASS: $*"; exit 0; }
