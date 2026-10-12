#!/bin/sh
# Installs sysbar-boost for root and lets the calling user run that one
# command without a password. Run it yourself, with sudo, from the checkout:
#   sudo sh contrib/install-boost.sh
set -eu
user=${SUDO_USER:?run with sudo}
dir=$(dirname "$0")
install -o root -g root -m 755 "$dir/sysbar-boost" /usr/local/sbin/sysbar-boost
rule=$(mktemp)
echo "$user ALL=(root) NOPASSWD: /usr/local/sbin/sysbar-boost" >"$rule"
visudo -cf "$rule" >/dev/null
install -o root -g root -m 440 "$rule" /etc/sudoers.d/sysbar-boost
rm -f "$rule"
echo "installed /usr/local/sbin/sysbar-boost and /etc/sudoers.d/sysbar-boost"
