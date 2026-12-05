"""One socket-activated request. All service-side paths derive from constants and 16 UUID bytes."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import socket
import stat
import struct
import subprocess
import sys

DATA = Path("/var/lib/kala")
VIEWS = Path("/var/lib/worldapp-journals")
KALA = "/usr/local/bin/kala"
RECEIPT = "user.worldapp.publish_v1"
ACCOUNT = "worldapp@localhost"


class Refused(Exception):
    pass


def require(condition, message):
    if not condition:
        raise Refused(message)


def read_exact(conn, length):
    data = bytearray()
    while len(data) < length:
        block = conn.recv(length - len(data))
        require(block, "incomplete candidate")
        data.extend(block)
    return bytes(data)


def sync_dir(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def command(args, error, capture=False):
    result = subprocess.run(args, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                            timeout=240, check=False)
    require(result.returncode == 0, error)
    return result.stdout


def validate(path):
    command([KALA, "doctor", path], "journal failed kala doctor")
    info = json.loads(command([KALA, "info", path, "--json"], "cannot read journal", True))
    require(info["recovery"]["bytes_cut"] == 0, "journal contains an incomplete tail")
    schema = json.loads(command([KALA, "schema", path, "--json"], "cannot read schema", True))
    require(all(n["name"] != "_KALA_SYSTEM" for n in schema["node_types"]),
            "system journals cannot be published")


def metadata(path):
    try:
        return path.lstat()
    except FileNotFoundError:
        return None


def link_journal(ident, target, endpoint="/run/worldapp-kala-link.sock"):
    expected = target.lstat()
    with socket.socket(socket.AF_UNIX) as broker:
        broker.settimeout(30)
        broker.connect(endpoint)
        broker.sendall(struct.pack("!16sQQ", ident, expected.st_dev, expected.st_ino))
        require(broker.recv(1) == b"K", "journal link incomplete; retry with original candidate")


def publish(conn, db, views, uid, link):
    peer = struct.unpack("3i", conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[1]
    require(peer == uid, "unauthorized local identity")
    magic, ident, size = struct.unpack("!4s16sQ", read_exact(conn, 28))
    require(magic == b"WKP1" and 0 < size <= 1 << 30, "invalid request")
    world = "wa_" + ident.hex()
    target = db / (world + ".kala")
    view = views / target.name
    accounts = metadata(db / "system.kala")
    require(accounts is not None and stat.S_ISREG(accounts.st_mode), "accounts database unavailable")
    private = db / ".worldapp-publish"
    private.mkdir(mode=0o700, exist_ok=True)
    with (private / "publish.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        # A killed worker may leave this name behind. Unlink before exclusive
        # create: it may already link to a published, now actively written inode.
        stage = private / "candidate"
        stage.unlink(missing_ok=True)
        try:
            with stage.open("xb") as out:
                digest = hashlib.sha256()
                remaining = size
                while remaining:
                    chunk = conn.recv(min(remaining, 1 << 20))
                    require(chunk, "incomplete candidate")
                    out.write(chunk)
                    digest.update(chunk)
                    remaining -= len(chunk)
                require(read_exact(conn, 32) == digest.digest(), "checksum mismatch")
                require(not conn.recv(1), "unexpected trailing bytes")
                out.flush()
                os.fsync(out.fileno())
            receipt = ident + struct.pack("!Q", size) + digest.digest()
            existing = metadata(target)
            linked = metadata(view)
            if existing is None:
                require(linked is None, "journal view already exists")
                validate(stage)
                os.setxattr(stage, RECEIPT, receipt, os.XATTR_CREATE)
                command(["/usr/bin/setfacl", "--set", f"u::rw-,u:{uid}:r--,g::---,m::r--,o::---",
                         stage], "cannot set journal ACL")
                with stage.open("rb") as ready:
                    os.fsync(ready.fileno())
                os.link(stage, target)
            else:
                require(stat.S_ISREG(existing.st_mode) and existing.st_uid == os.geteuid(),
                        "existing world is not a managed journal")
                require(linked is None or os.path.samestat(existing, linked),
                        "journal view conflicts with existing world")
                try:
                    original = os.getxattr(target, RECEIPT, follow_symlinks=False)
                except OSError:
                    raise Refused("existing world has no publication receipt") from None
                require(original == receipt, "campaign already has a different candidate")
                # A normal writer may have appended since publication. Validate
                # the original prefix without opening or locking it for writing.
                with target.open("rb") as live:
                    prefix = hashlib.sha256()
                    left = size
                    while left:
                        block = live.read(min(left, 1 << 20))
                        require(block, "published journal was truncated")
                        prefix.update(block)
                        left -= len(block)
                    require(prefix.digest() == digest.digest(), "published journal has diverged")
            # The receipt records the original digest even after gameplay appends.
            sync_dir(db)
            acl = command(["/usr/bin/getfacl", "-cpn", target], "cannot verify journal ACL", True)
            require(set(acl.decode().split()) == {"user::rw-", f"user:{uid}:r--", "group::---",
                                                  "mask::r--", "other::---"}, "journal ACL mismatch")
            if linked is None:
                link(ident, target)
            require(os.path.samestat(target.lstat(), view.lstat()), "journal inode mismatch")
            sync_dir(views)
            for privilege in ("read", "write"):
                command([KALA, "user", "grant", db, ACCOUNT, privilege, world],
                        "account grant incomplete; retry with original candidate")
            return world
        finally:
            stage.unlink(missing_ok=True)


def serve(conn, db=DATA, views=VIEWS, link=link_journal):
    conn.settimeout(30)
    try:
        world = publish(conn, db, views, pwd.getpwnam("liqrgv").pw_uid, link)
        reply = "OK " + world
    except Refused as exc:
        reply = "ERROR " + str(exc)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
        # Do not echo candidate content or administrative command output.
        print("publisher failure:", type(exc).__name__, "errno", getattr(exc, "errno", None), file=sys.stderr)
        reply = "ERROR publication incomplete; retry with original candidate"
    conn.sendall((reply + "\n").encode())


if __name__ == "__main__":
    os.umask(0o077)
    with socket.socket(fileno=0) as connection:
        serve(connection)
