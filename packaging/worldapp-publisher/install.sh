#!/usr/bin/env bash
set -euo pipefail
[[ $(id -u) == 0 ]]
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
unit_dir=/usr/local/lib/systemd/system
worker_dir=/usr/local/libexec/worldapp-kala-publisher
app_uid=$(id -u liqrgv)
[[ -x /usr/local/bin/kala && -x /usr/bin/setfacl && -x /usr/bin/getfacl ]]
[[ $(stat -c '%U:%a' /var/lib/kala) == kala:700 ]]
[[ $(stat -c '%U:%a' /var/lib/worldapp-journals) == kala:750 ]]
[[ $(stat -c '%d' /var/lib/kala) == "$(stat -c '%d' /var/lib/worldapp-journals)" ]]
expected_acl=$(printf 'user::rwx\nuser:%s:r-x\ngroup::---\nmask::r-x\nother::---' "$app_uid")
[[ $(getfacl -cpn /var/lib/worldapp-journals) == "$expected_acl" ]]
[[ -f /var/lib/kala/system.kala && ! -L /var/lib/kala/system.kala ]]
install -d -o root -g root -m 0755 "$worker_dir" "$unit_dir"
install_file() {
    local src=$1 dest=$2 mode=$3 temp
    temp=$(mktemp -- "${dest}.XXXXXXXX")
    install -o root -g root -m "$mode" "$src" "$temp"
    mv -fT -- "$temp" "$dest"
}
install_file "$source_dir/worldapp-kala-publish" /usr/local/bin/worldapp-kala-publish 0755
install_file "$source_dir/receiver.py" "$worker_dir/receiver.py" 0644
build=$(mktemp -d)
trap 'rm -r -- "$build"' EXIT
cc -static -O2 -Wall -Wextra -Werror "$source_dir/journal-link.c" -o "$build/journal-link"
install_file "$build/journal-link" "$worker_dir/journal-link" 0755
for unit in worldapp-kala-link.socket worldapp-kala-link@.service worldapp-kala-publish.socket worldapp-kala-publish@.service; do
    install_file "$source_dir/$unit" "$unit_dir/$unit" 0644
done
systemd-analyze verify "$unit_dir"/worldapp-kala-{publish,link}{.socket,@.service}
systemctl daemon-reload
systemctl enable --now worldapp-kala-link.socket worldapp-kala-publish.socket
