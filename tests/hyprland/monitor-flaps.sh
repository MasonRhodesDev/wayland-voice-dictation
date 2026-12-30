. /tests/session.sh

flap() { for _ in $(seq $1); do remove_monitor C; sleep 0.4; add_monitor C; sleep 0.4; done; sleep 4; }

for monitor in A B C; do add_monitor $monitor; done
start_daemon
screens off
flap 5
report "5 flaps"
before=$(ls /proc/$PID/fd | wc -l)
memory=$(awk '/VmRSS/{print $2}' /proc/$PID/status)
flap 25
report "30 flaps"
after=$(ls /proc/$PID/fd | wc -l)
[ "$after" -le "$((before + 4))" ] || die "open files grew from $before to $after"
grown=$(($(awk '/VmRSS/{print $2}' /proc/$PID/status) - memory))
[ "$grown" -le 10000 ] || die "25 flaps cost $grown kB of memory"
wait_for_surfaces 1 C
pass "a monitor that keeps dropping out costs no files and no memory"
