#!/bin/sh
# faygo-killswitch — root helper. Invoked ONLY as: sudo -n faygo-killswitch {enable|disable|status}
# Owns ONLY `table inet faygo_killswitch`. `enable` reads "<kind> <addr>" lines on stdin:
#   kind in vpn|ctl|dns  (addr = IPv4/IPv6[/prefix]),  or "lan 0|1".
set -eu
umask 022
PATH=/usr/sbin:/usr/bin:/sbin:/bin; export PATH
NFT=/usr/sbin/nft
T=faygo_killswitch
TUN=faygo0
MARK=0x00006667
MARKER=/run/faygo-killswitch.armed
MAX=64

die() { echo "faygo-killswitch: $*" >&2; exit 2; }
el()  { if [ -n "$1" ]; then printf 'elements = { %s }' "$1"; fi; }

ks_disable() {
    printf 'table inet %s\ndelete table inet %s\n' "$T" "$T" | "$NFT" -f -
    rm -f "$MARKER"
}

ks_status() {
    if "$NFT" list table inet "$T" >/dev/null 2>&1; then
        : > "$MARKER"
        chmod 0644 "$MARKER"
        echo armed
    else
        rm -f "$MARKER"
        echo off
    fi
}

ks_enable() {
    v4= v6= c4= c6= d4= d6= lan=1 n=0
    while IFS= read -r line || [ -n "$line" ]; do
        [ -n "$line" ] || continue
        n=$((n + 1)); [ "$n" -le "$MAX" ] || die "too many entries"
        kind=${line%% *}; val=${line#* }
        case "$val" in ''|*[!0-9a-fA-F:./]*) die "invalid value";; esac
        [ "${#val}" -le 43 ] || die "value too long"
        case "$val" in *:*) fam=6 ;; *) fam=4 ;; esac
        case "$kind$fam" in
            lan4) case "$val" in 0|1) lan=$val ;; *) die "lan must be 0|1" ;; esac ;;
            vpn4) v4="$v4${v4:+, }$val" ;;  vpn6) v6="$v6${v6:+, }$val" ;;
            ctl4) c4="$c4${c4:+, }$val" ;;  ctl6) c6="$c6${c6:+, }$val" ;;
            dns4) d4="$d4${d4:+, }$val" ;;  dns6) d6="$d6${d6:+, }$val" ;;
            *) die "invalid kind" ;;
        esac
    done
    LAN=
    if [ "$lan" = 1 ]; then
        LAN='ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 224.0.0.0/4, 255.255.255.255 } accept
        ip6 daddr { fe80::/10, fc00::/7, ff00::/8 } accept'
    fi

    "$NFT" -f - <<EOF
table inet $T
delete table inet $T
table inet $T {
    set vpn4 { type ipv4_addr; flags interval; auto-merge; $(el "$v4") }
    set vpn6 { type ipv6_addr; flags interval; auto-merge; $(el "$v6") }
    set ctl4 { type ipv4_addr; flags interval; auto-merge; $(el "$c4") }
    set ctl6 { type ipv6_addr; flags interval; auto-merge; $(el "$c6") }
    set dns4 { type ipv4_addr; flags interval; auto-merge; $(el "$d4") }
    set dns6 { type ipv6_addr; flags interval; auto-merge; $(el "$d6") }

    chain allow {
        oifname "lo" accept
        oifname "$TUN" accept
        meta mark $MARK accept
        oifname { "docker0", "virbr0" } accept
        oifname "br-*" accept
        oifname "veth*" accept
        ip  daddr @vpn4 accept
        ip6 daddr @vpn6 accept
        ip  daddr @ctl4 tcp dport 443 accept
        ip6 daddr @ctl6 tcp dport 443 accept
        meta l4proto { tcp, udp } th dport { 53, 853 } jump dns_gate
        udp sport 68  udp dport 67  accept
        udp sport 546 udp dport 547 accept
        ip6 daddr { fe80::/10, ff02::/16 } icmpv6 type { nd-router-solicit, nd-neighbor-solicit, nd-neighbor-advert, mld2-listener-report } accept
        $LAN
    }
    chain dns_gate {
        ip  daddr @dns4 accept
        ip6 daddr @dns6 accept
        reject with icmpx type admin-prohibited
    }
    chain output {
        type filter hook output priority filter; policy accept;
        jump allow
        meta l4proto tcp reject with tcp reset
        reject with icmpx type admin-prohibited
    }
    chain forward {
        type filter hook forward priority filter; policy accept;
        iifname "$TUN" accept
        jump allow
        reject with icmpx type admin-prohibited
    }
}
EOF
    : > "$MARKER"; chmod 0644 "$MARKER"
}

[ "$(id -u)" = 0 ] || die "must run as root"
[ $# -eq 1 ] || die "usage: faygo-killswitch enable|disable|status"
case "$1" in
    enable) ks_enable ;;
    disable) ks_disable ;;
    status) ks_status ;;
    *) die "usage: faygo-killswitch enable|disable|status" ;;
esac
