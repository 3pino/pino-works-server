#!/bin/bash
# Check only. Do not install a Samba include or change a running service.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd)
conf=$here/pinohub-share.conf

sh -n "$here/storage-ready.sh"
bash -n "$here/install.sh"
get() {
    testparm -s --section-name=pinohub-share --parameter-name="$1" "$conf" 2>/dev/null
}
[[ $(get 'path') == /media/sanpino/ssd_share01/pinohub-share ]]
[[ $(get 'available') == Yes ]]
[[ $(get 'read only') == No ]]
[[ $(get 'vfs objects') == 'recycle streams_xattr' ]]
[[ $(get 'recycle:repository') == '.disnans-recycle/%t' ]]
[[ $(get 'guest ok') == No ]]
[[ $(get 'valid users') == sanpino ]]
[[ $(get 'force user') == disnans-smb ]]
[[ $(get 'follow symlinks') == No ]]
[[ $(get 'wide links') == No ]]
[[ $(get 'hosts deny') == ALL ]]
[[ $(get 'veto files') == '/.trash/.pino-shared-id/.disnans-*/' ]]
[[ $(get 'preexec') == /usr/local/libexec/pino-disnans-storage-ready ]]
[[ $(get 'preexec close') == Yes ]]
testparm -s "$conf" >/dev/null
printf 'Pinohub Share Samba fragment passes checks\n'
