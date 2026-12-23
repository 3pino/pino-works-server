#!/bin/bash
# Publish the [pinohub-share] share (Pinohub Share) on cucum-ubu24. Run as root from the staged folder. The server
# must be running with DISNANS_SMB_GROUP, which prepares the folder for deletions.
# Run it again to apply a changed fragment. Existing shares and passwords are not changed.
set -euo pipefail
umask 022
[[ $EUID == 0 && $(hostname -s) == cucum-ubu24 ]] || { echo 'Run as root on cucum-ubu24' >&2; exit 1; }
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$(cd -- "$(dirname -- "$0")" && pwd)
smb=disnans-smb
login=sanpino
conf=/etc/samba/smb.conf
fragment=/etc/samba/pino-disnans.conf
ready=/usr/local/libexec/pino-disnans-storage-ready
include="include = $fragment"

[[ $(getent passwd "$smb" | cut -d: -f7) == /usr/sbin/nologin ]]
[[ $(passwd -S "$smb" | awk '{print $2}') == L ]]
pdbedit -L | cut -d: -f1 | grep -qx "$login"

install -D -o root -g root -m 0755 "$here/storage-ready.sh" "$ready"
# Traversal only: the Samba user cannot list the mount points.
setfacl -m "u:$smb:--x" /media/sanpino
# The same checks and the same user as a client connection.
runuser -u "$smb" -- "$ready" </dev/null || { echo 'The share is not ready' >&2; exit 1; }

install -o root -g root -m 0644 "$here/pinohub-share.conf" "$fragment"
new=$(mktemp)
trap 'rm -f -- "$new"' EXIT
cp -- "$conf" "$new"
grep -qxF "$include" "$new" || printf '\n%s\n' "$include" >>"$new"
testparm -s "$new" >/dev/null 2>&1 || { echo 'testparm rejected the new configuration' >&2; exit 1; }
[[ $(testparm -s --section-name=pinohub-share --parameter-name='vfs objects' "$new" 2>/dev/null) == 'recycle streams_xattr' ]]
[[ -e $conf.before-disnans ]] || cp -p -- "$conf" "$conf.before-disnans"
install -o root -g root -m 0644 "$new" "$conf"
systemctl reload smbd
# Connected clients keep the old settings until they reconnect.
smbcontrol smbd close-share pinohub-share
# The share's former name. The new fragment no longer has it.
smbcontrol smbd close-share disnans
printf 'Published [pinohub-share]\n'
