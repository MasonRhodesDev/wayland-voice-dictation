. /tests/session.sh

flap() { for _ in $(seq $1); do remove_monitor C; sleep 0.4; add_monitor C; sleep 0.4; done; sleep 4; }

for monitor in A B C; do add_monitor $monitor; done
start_daemon
screens off
flap 5
report "5 flaps"
before=$(ls /proc/$PID/fd | wc -l)
flap 25
report "30 flaps"
after=$(ls /proc/$PID/fd | wc -l)
[ "$after" -le "$((before + 4))" ] || die "open files grew from $before to $after"
overlay_surfaces C
[ "$SURFACES" = 1 ] || die "monitor C has $SURFACES overlay surfaces"
pass "a monitor that keeps dropping out costs no files"
