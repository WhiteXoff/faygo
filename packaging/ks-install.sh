set -eu; umask 022; PATH=/usr/sbin:/usr/bin:/sbin:/bin
uid=${PKEXEC_UID:-${SUDO_UID:-}}; [ -n "$uid" ] || { echo "run via pkexec or sudo" >&2; exit 2; }
user=$(id -nu "$uid")
H=/usr/local/libexec/faygo-killswitch; S=/etc/sudoers.d/faygo-killswitch
command -v nft >/dev/null || { echo "nftables not installed" >&2; exit 3; }
tmp=$(mktemp); trap 'rm -f "$tmp" "$tmp.s"' EXIT
cat > "$tmp"; head -n1 "$tmp" | grep -qx '#!/bin/sh' || { echo "bad helper payload" >&2; exit 4; }
install -d -o root -g root -m 0755 /usr/local/libexec
install -o root -g root -m 0755 "$tmp" "$H"
cat > "$tmp.s" <<EOF
# managed by faygo kill-switch install
Defaults!$H !requiretty
$user ALL=(root) NOPASSWD: $H enable, $H disable, $H status
EOF
visudo -cqf "$tmp.s"
install -o root -g root -m 0440 "$tmp.s" "$S"
echo "installed for $user"
