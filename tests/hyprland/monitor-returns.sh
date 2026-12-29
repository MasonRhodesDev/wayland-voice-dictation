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
overlay_surfaces C
[ "$SURFACES" = 1 ] || die "monitor C has $SURFACES overlay surfaces"
grim -o C /out/returned-1.png
sleep 0.4
grim -o C /out/returned-2.png
! cmp -s /out/returned-1.png /out/returned-2.png || die "the overlay on monitor C does not move"
pass "the overlay is back on monitor C in the same process"
