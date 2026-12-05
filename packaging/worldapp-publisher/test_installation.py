"""Linux integration drill. Run as root on the target host. Only temporary worlds are used."""
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import sys
import tempfile
import uuid

HERE = Path(__file__).resolve().parent
KALA = "/usr/local/bin/kala"
APP = pwd.getpwnam("liqrgv")
SERVICE = pwd.getpwnam("kala")
DENIED = pwd.getpwnam("www-data")


def as_user(user, args, **kw):
    return subprocess.run(args, user=user.pw_uid, group=user.pw_gid, extra_groups=[],
                          cwd="/", capture_output=True, check=True, **kw)


def owned(path, user, mode):
    os.chown(path, user.pw_uid, user.pw_gid)
    os.chmod(path, mode)


@contextmanager
def systemd_sockets(root, db, views):
    # Install transient copies of the shipped units under unique names. The
    # worker, account DB, both dirfds and both socket names point at the drill.
    prefix = "worldapp-drill-" + uuid.uuid4().hex[:12]
    unit_dir = Path("/run/systemd/system")
    app_socket, link_socket = root / "app.sock", root / "link.sock"
    adapter = root / "test_worker.py"
    adapter.write_text(
        "import errno, os, runpy, socket\nfrom pathlib import Path\n"
        "api = runpy.run_path('/usr/local/libexec/worldapp-kala-publisher/receiver.py')\n"
        f"views = Path({str(views)!r})\n"
        "def link(ident, target):\n"
        f"    if Path({str(root / 'old-link')!r}).exists():\n"
        "        try: os.link(target, views / target.name)\n"
        "        except OSError as exc:\n"
        "            assert exc.errno == errno.EXDEV, exc\n"
        "            raise api['Refused']('drill confirmed EXDEV') from None\n"
        "        raise AssertionError('expected separate systemd mounts')\n"
        f"    api['link_journal'](ident, target, {str(link_socket)!r})\n"
        f"api['serve'](socket.socket(fileno=0), Path({str(db)!r}), views, link)\n"
    )
    os.chmod(adapter, 0o644)
    units = []
    def systemctl(*args, check=True):
        subprocess.run(["systemctl", *args], check=check, stdout=subprocess.DEVNULL)
    try:
        for role in ["link", "publish"]:
            for suffix in [".socket", "@.service"]:
                name = "worldapp-kala-" + role + suffix
                body = (HERE / name).read_text().replace("/var/lib/kala", str(db)).replace(
                    "/var/lib/worldapp-journals", str(views)).replace(
                    "/run/worldapp-kala-publish.sock", str(app_socket)).replace(
                    "/run/worldapp-kala-link.sock", str(link_socket)).replace(
                    "worldapp-kala-link.socket", prefix + "-link.socket").replace(
                    "/usr/local/libexec/worldapp-kala-publisher/receiver.py", str(adapter))
                unit = unit_dir / (prefix + "-" + role + suffix)
                units.append(unit)
                unit.write_text(body)
        systemctl("daemon-reload")
        systemctl("start", prefix + "-publish.socket")
        yield app_socket, link_socket
    finally:
        systemctl("stop", prefix + "-publish.socket", prefix + "-link.socket", check=False)
        for unit in units:
            unit.unlink(missing_ok=True)
        systemctl("daemon-reload")


def drill(root):
    os.chmod(root, 0o711)
    db, views = root / "db", root / "views"
    for d in [db, views]:
        d.mkdir()
        owned(d, SERVICE, 0o700)
    subprocess.run(["setfacl", "-m", f"u:{APP.pw_uid}:rx", views], check=True)
    client = Path("/usr/local/bin/worldapp-kala-publish")
    candidate = root / "fixture"
    fixture = HERE.parents[1] / "crates/kala-cli/tests/fixtures/format6-6a051ce"
    shutil.copyfile(fixture / "varrow.bin", candidate)
    os.chmod(candidate, 0o644)
    as_user(SERVICE, [KALA, "user", "add", db, "worldapp@localhost", "--trust"])
    with systemd_sockets(root, db, views) as (endpoint, broker):
        # Only the validation worker's identity may contact the link broker.
        as_user(APP, ["test", "!", "-w", broker])
        ident = str(uuid.uuid4())
        world = "wa_" + uuid.UUID(ident).hex
        target, view = db / (world + ".kala"), views / (world + ".kala")
        def attempt(path, expected=True):
            code = "import runpy,sys; print(runpy.run_path(sys.argv[1])['publish'](*sys.argv[2:]))"
            out = subprocess.run([sys.executable, "-I", "-c", code, client, ident, path, endpoint],
                       user=APP.pw_uid, group=APP.pw_gid, extra_groups=[], cwd="/",
                       capture_output=True, timeout=45)
            assert (out.returncode == 0) == expected, out.stderr
            return out.stderr
        bad = root / "bad"
        bad.write_bytes(b"broken")
        attempt(bad, False)
        bad.write_bytes((fixture / "system.bin").read_bytes())
        attempt(bad, False)
        bad.write_bytes(candidate.read_bytes() + b"torn")
        attempt(bad, False)
        assert not target.exists() and not view.exists()
        # Preexisting unmanaged destinations must survive even with identical bytes.
        shutil.copyfile(candidate, target)
        owned(target, SERVICE, 0o600)
        attempt(candidate, False)
        assert not view.exists()
        target.unlink()
        view.write_bytes(b"conflicting-view")
        attempt(candidate, False)
        assert view.read_bytes() == b"conflicting-view" and not target.exists()
        view.unlink()
        old_link = root / "old-link"
        old_link.touch()
        assert b"drill confirmed EXDEV" in attempt(candidate, False)
        assert target.exists() and not view.exists()
        partial_inode = target.stat().st_ino
        old_link.unlink()
        attempt(candidate)
        assert target.stat().st_ino == partial_inode
        inode = target.stat().st_ino
        assert target.samefile(view) and target.read_bytes() == candidate.read_bytes()
        assert target.stat().st_uid == SERVICE.pw_uid
        as_user(APP, ["test", "-r", view])
        as_user(APP, ["test", "!", "-w", view])
        as_user(APP, ["test", "!", "-r", target])
        as_user(DENIED, ["test", "!", "-r", view])
        change = root / "write.edn"
        change.write_text("[:create :CHARACTER :publish_drill]")
        as_user(SERVICE, [KALA, "transact", target, change])
        committed = hashlib.file_digest(target.open("rb"), "sha256").digest()
        # Recreate the on-disk state after a crash before linking/granting.
        view.unlink()
        as_user(SERVICE, [KALA, "user", "revoke", db, "worldapp@localhost", "write", world])
        attempt(candidate)
        grants = as_user(SERVICE, [KALA, "user", "list", db]).stdout.decode()
        row = next(row for row in grants.splitlines() if "worldapp@localhost" in row)
        assert "read:" + world in row and "write:" + world in row and "*" not in row, row
        bad.write_bytes(target.read_bytes())
        attempt(bad, False)
        assert target.stat().st_ino == inode and target.samefile(view)
        assert hashlib.file_digest(view.open("rb"), "sha256").digest() == committed
        # A fresh UUID also succeeds in one call under the installed policies.
        ident = str(uuid.uuid4())
        second = "wa_" + uuid.UUID(ident).hex + ".kala"
        attempt(candidate)
        assert (db / second).samefile(views / second)
        assert (db / second).read_bytes() == candidate.read_bytes()
        print("Passed socket-activated systemd drill: EXDEV reproduced, partial publish repaired, ACLs, grants and retries after append verified.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="worldapp-publish-drill-", dir="/var/lib") as tmp:
        drill(Path(tmp))
