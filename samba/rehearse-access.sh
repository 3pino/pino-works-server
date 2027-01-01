#!/bin/bash
# Verify the Disnans permission layout on the production host without changing Samba,
# granting traversal on the real mount parents, or exposing production data.
set -euo pipefail
umask 077
[[ $EUID == 0 && $(hostname -s) == cucum-ubu24 ]] || { echo 'Run as root on cucum-ubu24' >&2; exit 1; }
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
mnt=/media/sanpino/ssd_share01
app=sanpino
smb=disnans-smb
[[ $(findmnt -rn --mountpoint "$mnt" -o FSTYPE,UUID) == 'ext4 ea707946-db3f-4d64-a1e4-7ef4e0c3e1ab' ]]

if ! getent passwd "$smb" >/dev/null; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "$smb"
fi
[[ $(getent passwd "$smb" | cut -d: -f7) == /usr/sbin/nologin ]]
[[ $(id -gn "$smb") == "$smb" && $(id -nG "$smb") == "$smb" ]]
[[ $(passwd -S "$smb" | awk '{print $2}') == L ]]

trial=$(mktemp -d "$mnt/.disnans-access-rehearsal.XXXXXXXX")
trap 'rm -rf -- "$trial"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
cd -- "$trial"
# Use an inherited current directory so we do not give the new Unix user any
# access to the real mount parents during this experiment.
chown "$app:$smb" .
chmod 0750 .
install -d -o "$app" -g "$smb" -m 0750 attachments
install -d -o "$app" -g "$smb" -m 2770 ordinary
install -d -o "$app" -g "$smb" -m 0700 .trash
setfacl -m "d:u:$app:rwx" ordinary
name=$'添付が.txt'
long=$(printf '%0251d.txt' 0)
[[ ${#long} == 255 ]]
for f in "attachments/$name" "attachments/$long"; do
    printf '%s\n' proof > "$f"
    chown "$app:$smb" "$f"
    chmod 0640 "$f"
done
printf '%s\n' hidden > .trash/proof

as_smb() { runuser -u "$smb" -- "$@" </dev/null; }
refuse() {
    if as_smb "$@" 2>/dev/null; then
        printf 'Unexpected permission: %s\n' "$1" >&2
        exit 1
    fi
}
printf 'Checking attachment and ordinary folder permissions on ext4\n'
for f in "attachments/$name" "attachments/$long"; do
    as_smb cmp -s -- "$f" "$f"
    refuse sh -c 'printf new >> "$1"' sh "$f"
    refuse mv -f -- "$f" ordinary/moved
    refuse rm -f -- "$f"
    refuse ln -- "$f" ordinary/linked
    as_smb cp -- "$f" "ordinary/${f##*/}"
    runuser -u "$app" -- cmp -s -- "$f" "ordinary/${f##*/}"
    as_smb rm -f -- "ordinary/${f##*/}"
done
refuse mkdir -- new-top-level
refuse sh -c 'test -r "$1"' sh .trash/proof
refuse ls -- .trash
as_smb sh -c 'printf first > ordinary/both.txt'
runuser -u "$app" -- sh -c 'printf checked > ordinary/both.txt'
as_smb sh -c 'printf checked | cmp -s ordinary/both.txt -'
as_smb rm -f -- ordinary/both.txt
printf 'Dedicated Unix user: attachment and root protection, ordinary writes, and 255-byte names verified\n'
