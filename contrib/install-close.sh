#!/bin/sh
# Installs sysbar-close and its core list for root, and lets the calling user
# run that one command without a password. Run it yourself, with sudo, from
# the checkout:
#   sudo sh contrib/install-close.sh
set -eu
user=${SUDO_USER:?run with sudo}
dir=$(dirname "$0")
install -o root -g root -m 755 "$dir/sysbar-close" /usr/local/sbin/sysbar-close
install -o root -g root -m 755 -d /usr/local/share/sysbar
install -o root -g root -m 644 "$dir/core.txt" /usr/local/share/sysbar/core.txt
rule=$(mktemp)
echo "$user ALL=(root) NOPASSWD: /usr/local/sbin/sysbar-close" >"$rule"
visudo -cf "$rule" >/dev/null
install -o root -g root -m 440 "$rule" /etc/sudoers.d/sysbar-close
rm -f "$rule"
echo "installed /usr/local/sbin/sysbar-close, /usr/local/share/sysbar/core.txt and /etc/sudoers.d/sysbar-close"
