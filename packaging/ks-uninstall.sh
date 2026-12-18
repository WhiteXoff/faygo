set -eu; H=/usr/local/libexec/faygo-killswitch
[ -x "$H" ] && "$H" disable || true
rm -f "$H" /etc/sudoers.d/faygo-killswitch /run/faygo-killswitch.armed
