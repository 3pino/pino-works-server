#!/bin/sh
# Samba preexec. The marker value must match DISNANS_SHARED_ID.
# Fail closed before entering the share. This does not mount anything.
set -eu
mnt=/media/sanpino/ssd_share01
root=$mnt/pinohub-share
uuid=ea707946-db3f-4d64-a1e4-7ef4e0c3e1ab
marker=$root/.pino-shared-id

[ -d "$root" ] && [ ! -L "$root" ] || exit 1
for folder in public disnans-attachments; do
    [ -d "$root/$folder" ] && [ ! -L "$root/$folder" ] || exit 1
done
# Samba deletes for good when it cannot move a file into the recycle folder.
recycle=$root/.disnans-recycle
[ -d "$recycle" ] && [ ! -L "$recycle" ] && [ -w "$recycle" ] && [ -x "$recycle" ] || exit 1
# The server's databases are not for this user (Samba hides them too).
[ ! -r "$root/.pino-data" ] || [ ! -e "$root/.pino-data" ] || exit 1
[ -f "$marker" ] && [ ! -L "$marker" ] || exit 1
[ "$(/usr/bin/findmnt -rn --mountpoint "$mnt" -o FSTYPE,UUID)" = "ext4 $uuid" ] || exit 1
[ "$(/usr/bin/findmnt -rn --target "$root" -o TARGET)" = "$mnt" ] || exit 1
id=pino-disnans-cucum-ssd-v1
printf '%s\n' "$id" | /usr/bin/cmp -s -- "$marker" - ||
    printf '%s' "$id" | /usr/bin/cmp -s -- "$marker" -
