#!/bin/sh
# Installs sysbar-clean for root and lets the calling user run that one
# command without a password. Run it yourself, with sudo, from the checkout:
#   sudo sh contrib/install-clean.sh
set -eu
user=${SUDO_USER:?run with sudo}
dir=$(dirname "$0")
install -o root -g root -m 755 "$dir/sysbar-clean" /usr/local/sbin/sysbar-clean
rule=$(mktemp)
echo "$user ALL=(root) NOPASSWD: /usr/local/sbin/sysbar-clean" >"$rule"
visudo -cf "$rule" >/dev/null
install -o root -g root -m 440 "$rule" /etc/sudoers.d/sysbar-clean
rm -f "$rule"
echo "installed /usr/local/sbin/sysbar-clean and /etc/sudoers.d/sysbar-clean"
