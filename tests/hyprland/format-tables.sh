. /tests/session.sh

send_new_format_tables() {
  for _ in $(seq $(($1 / 2))); do
    for skip in true false; do
      hyprctl eval "hl.config({ quirks = { skip_non_kms_dmabuf_formats = $skip } })" > /dev/null
      sleep 0.15
    done
  done
  sleep 1
}

for monitor in A B C; do add_monitor $monitor; done
start_daemon
report start
send_new_format_tables 20
report "20 format tables, screens on"
on=$(leaked_files)
screens off
send_new_format_tables 60
report "60 format tables, screens off"
off=$(leaked_files)
screens on
remove_monitor C
sleep 1
send_new_format_tables 20
report "20 format tables, monitor C gone"
gone=$(leaked_files)

[ "$on" -le "$SURFACES" ] || die "$on files stay open with the screens on"
[ "$off" -le "$SURFACES" ] || die "$off files stay open with the screens off"
[ "$gone" -le "$SURFACES" ] || die "$gone files stay open after monitor C is gone"
pass "the overlay closes the format tables"
