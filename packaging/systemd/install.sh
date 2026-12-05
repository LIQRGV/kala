#!/usr/bin/env bash
# Install a release build on a Linux host running systemd.
set -euo pipefail

die() { echo "kala installer: $*" >&2; exit 1; }
if [[ $# -lt 2 || $1 != --binary || $# -gt 3 || ($# == 3 && $3 != --password-stdin) ]]; then
    die "usage: install.sh --binary PATH [--password-stdin]"
fi
[[ $EUID == 0 ]] || die "run as root"
[[ -f $2 && -x $2 ]] || die "supply an executable Kala binary"
[[ -d /run/systemd/system ]] || die "systemd must be running"
source_binary=$(realpath -- "$2")
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
binary=/usr/local/bin/kala
unit_dir=/usr/local/lib/systemd/system
state=/var/lib/kala
umask 077
exec 9>/run/kala-install.lock
flock -x 9

if ! getent passwd kala >/dev/null; then
    useradd --system --user-group --home-dir "$state" --no-create-home --shell /usr/sbin/nologin kala
fi
IFS=: read -r _ _ kala_uid _ _ kala_home kala_shell < <(getent passwd kala)
[[ $kala_uid != 0 && $(id -gn kala) == kala && $kala_home == "$state" ]] ||
    die "expected a dedicated kala user and group with home $state"
case "$kala_shell" in
    */nologin|/bin/false|/usr/bin/false) ;;
    *) die "the existing kala account has a login shell" ;;
esac
[[ ! -L $state ]] || die "$state must be a directory, not a symlink"
if [[ -e $state ]]; then
    [[ -d $state && $(stat -c '%U:%G:%a' "$state") == kala:kala:700 ]] ||
        die "$state must be owned by kala:kala with mode 0700"
else
    install -d -o kala -g kala -m 0700 "$state"
fi

# Replace the running executable by rename. Existing processes keep their inode.
(umask 022; mkdir -p /usr/local/bin "$unit_dir")
temp_file=
bootstrap=
cleanup() {
    if [[ -n $temp_file ]]; then rm -f -- "$temp_file"; fi
    if [[ -n $bootstrap ]]; then runuser -u kala -- rm -rf -- "$bootstrap"; fi
}
trap cleanup EXIT
stage_file() {
    local source=$1 dest=$2 mode=$3
    temp_file=$(mktemp -- "${dest}.XXXXXX")
    install -m "$mode" -- "$source" "$temp_file"
}

stage_file "$source_binary" "$binary" 0755
version=$(runuser -u kala -- "$temp_file" --version)
[[ $version == "kala "* ]] || die "expected a Kala release binary"
if [[ ! -e $state/system.kala ]]; then
    # Publish only a fully password-protected account database. A retry after
    # interruption can never mistake a trust-only bootstrap for a finished one.
    bootstrap=$(runuser -u kala -- mktemp -d "$state/.bootstrap.XXXXXXXX")
    set_password=(runuser -u kala -- "$temp_file" user set "$bootstrap" root@localhost --password-stdin)
    if [[ ${3:-} == --password-stdin ]]; then
        "${set_password[@]}"
    else
        IFS= read -rs -p 'New password for Kala root@localhost: ' password </dev/tty
        printf '\n' >/dev/tty
        printf '%s\n' "$password" | "${set_password[@]}"
        unset password
    fi
    runuser -u kala -- ln -T -- "$bootstrap/system.kala" "$state/system.kala"
else
    # Preserve existing passwords, grants and worlds on reinstall.
    accounts=$(runuser -u kala -- "$temp_file" user list "$state")
    if awk '$1 == "root@localhost" && $2 == "trust" {found=1} END {exit !found}' <<<"$accounts"; then
        die "use kala user set to secure root@localhost in $state before installing"
    fi
fi

mv -fT -- "$temp_file" "$binary"
temp_file=
stage_file "$script_dir/kala.service" "$unit_dir/kala.service" 0644
mv -fT -- "$temp_file" "$unit_dir/kala.service"
temp_file=
systemctl daemon-reload
systemctl enable kala.service
systemctl restart kala.service
