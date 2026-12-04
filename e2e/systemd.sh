#!/usr/bin/env bash
# Run as root, only on a disposable systemd VM. Leaves the service installed.
set -euo pipefail
[[ $# == 3 && $1 == --disposable-vm && $EUID == 0 ]] || {
    echo 'usage (root, disposable machine): systemd.sh --disposable-vm KALA GO_TEST_BINARY' >&2
    exit 1
}
binary=$(realpath "$2")
driver=$(realpath "$3")
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
installer="$repo/packaging/systemd/install.sh"
state=/var/lib/kala
dropin=/etc/systemd/system/kala.service.d
tls=/etc/kala/tls
for path in "$state" "$dropin" /etc/kala /usr/local/bin/kala /run/kala; do
    [[ ! -e $path ]] || { echo "test requires a fresh VM: $path exists" >&2; exit 1; }
done
[[ $(systemctl show kala.service -p LoadState --value) == not-found ]]
if getent passwd kala >/dev/null; then echo 'kala account already exists' >&2; exit 1; fi
umask 077
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
root_pw=$(openssl rand -hex 24)
reader_pw=$(openssl rand -hex 24)
install_kala() { printf '%s\n' "$root_pw" | "$installer" --binary "$binary" --password-stdin; }
as_kala() { runuser -u kala -- /usr/local/bin/kala "$@"; }

# A failed credential setup must leave neither a published trust account nor a listener.
if "$installer" --binary "$binary" --password-stdin </dev/null; then exit 1; fi
[[ ! -e $state/system.kala && ! -e /run/kala/bolt.sock ]]
install_kala
systemctl is-enabled --quiet kala.service
systemd-analyze verify kala.service
[[ $(stat -c '%U:%a' "$state") == kala:700 ]]
as_kala create "$state/campaign.kala"
as_kala create "$state/other.kala"
python3 - <<'PY'
import socket, struct, time, os, stat
path = "/run/kala/bolt.sock"
for attempt in range(100):
    if os.path.exists(path):
        break
    time.sleep(0.1)
assert stat.S_IMODE(os.stat(path).st_mode) == 0o600
with socket.socket(socket.AF_UNIX) as sock:
    sock.settimeout(3)
    sock.connect(path)
    sock.sendall(bytes.fromhex("6060b017") + struct.pack(">IIII", 0x405, 0, 0, 0))
    assert sock.recv(4, socket.MSG_WAITALL) == bytes.fromhex("00000405")
PY
KALA_SYSTEMD_TEST_ROOT="$root_pw" "$driver" -test.run '^TestSystemdLifecycle$' -test.v
systemctl stop kala.service
sleep 3
[[ $(systemctl show kala.service -p ActiveState --value) == inactive && ! -e /run/kala/bolt.sock ]]
systemctl start kala.service

# Give the client its own IP and network stack.
ip netns add kala-client
ip link add kala-server type veth peer name kala-peer
ip link set kala-peer netns kala-client
ip addr add 192.0.2.1/30 dev kala-server
ip link set kala-server up
ip -n kala-client link set lo up
ip -n kala-client addr add 192.0.2.2/30 dev kala-peer
ip -n kala-client link set kala-peer up
ip netns exec kala-client python3 - <<'PY'
import errno, socket
with socket.socket() as sock:
    sock.settimeout(3)
    assert sock.connect_ex(("192.0.2.1", 7687)) == errno.ECONNREFUSED
PY
printf '%s\n' "$reader_pw" | as_kala user add "$state" narrator@192.0.2.2 --password-stdin
as_kala user grant "$state" narrator@192.0.2.2 read campaign
install -d -m 0755 /etc/kala "$tls" "$dropin"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=TestCA -keyout "$work/ca.key" -out "$work/ca.pem" 2>"$work/openssl.log"
printf 'subjectAltName=IP:192.0.2.1\nextendedKeyUsage=serverAuth\n' > "$work/extensions"
issue_certificate() {
    openssl req -new -newkey rsa:2048 -nodes -subj /CN=kala-test -keyout "$work/server.key" -out "$work/request" 2>>"$work/openssl.log"
    openssl x509 -req -in "$work/request" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial \
        -days 2 -extfile "$work/extensions" -out "$work/server.pem" 2>>"$work/openssl.log"
    install -m 0644 "$work/server.pem" "$tls/server.pem"
    install -o kala -g kala -m 0600 "$work/server.key" "$tls/server.key"
}
issue_certificate
sed -e 's/192\.0\.2\.10/192.0.2.1/g' -e 's/db\.example\.com/192.0.2.1/g' \
    "$repo/packaging/systemd/remote-tls.conf" > "$dropin/remote-tls.conf"
systemctl daemon-reload
systemctl restart kala.service

remote_test() {
    ip netns exec kala-client env SSL_CERT_FILE="$work/ca.pem" KALA_SYSTEMD_TEST_READER="$reader_pw" \
        KALA_SYSTEMD_TEST_URI=bolt+s://192.0.2.1:7687 "$driver" -test.run '^TestSystemdRemote$' -test.v
}
wait_for_cert() {
    local wanted observed
    wanted=$(openssl x509 -in "$tls/server.pem" -noout -fingerprint -sha256)
    for ((i=0; i<100; i++)); do
        if observed=$(ip netns exec kala-client timeout 3 openssl s_client -connect 192.0.2.1:7687 \
            -verify_return_error -verify_ip 192.0.2.1 -CAfile "$work/ca.pem" </dev/null 2>/dev/null |
            openssl x509 -noout -fingerprint -sha256 2>/dev/null) && [[ $wanted == "$observed" ]]; then return; fi
        sleep 0.1
    done
    echo 'server did not present the expected certificate' >&2; return 1
}
wait_for_cert
remote_test
before=$(systemctl show kala.service -p MainPID --value)
issue_certificate
systemctl reload kala.service
wait_for_cert
[[ $(systemctl show kala.service -p MainPID --value) == "$before" ]]
# Reject a broken candidate while the installed binary is still usable.
if "$installer" --binary /bin/false </dev/null; then exit 1; fi
cmp "$binary" /usr/local/bin/kala
# A new binary install must preserve the credential, fact, TLS files and drop-in.
"$installer" --binary "$binary" </dev/null
wait_for_cert
remote_test
echo 'Systemd lifecycle, remote access, upgrade and certificate rotation passed.'
