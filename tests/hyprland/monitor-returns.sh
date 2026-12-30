. /tests/session.sh

mkdir -p /root/.config/voice-dictation/ui
cp /tests/moving.slint /root/.config/voice-dictation/ui/dictation.slint
for monitor in A B C; do add_monitor $monitor; done
start_daemon
report start

remove_monitor C
sleep 13
report "C away for 13 s"
add_monitor C
sleep 7
report "C back for 7 s"
wait_for_surfaces 1 C
grim -o C /out/returned-1.png
sleep 0.4
grim -o C /out/returned-2.png
[ -s /out/returned-1.png ] && [ -s /out/returned-2.png ] && [ "$(md5sum < /out/returned-1.png)" != "$(md5sum < /out/returned-2.png)" ] || die "the overlay on monitor C does not move"
pass "the overlay is back on monitor C in the same process"
