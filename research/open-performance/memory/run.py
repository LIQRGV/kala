"""Use private copies on the filesystem containing --scratch; run on Linux."""
import argparse
import csv
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def command(exe, *args):
    return subprocess.check_output([exe, *args], text=True).strip()


def reset(path, size):
    # Only private files created in TemporaryDirectory are passed here.
    with path.open("r+b") as f:
        f.truncate(size)
    Path(str(path) + ".checkpoint.1").unlink(missing_ok=True)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("exe", type=Path)
    p.add_argument("journal", type=Path, help="large journal, without a checkpoint tail")
    p.add_argument("--scratch", required=True)
    args = p.parse_args()
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow("worlds,trial,mode,steady_pss_kib,peak_pss_kib,samples,commits,status".split(","))
    with tempfile.TemporaryDirectory(dir=args.scratch) as temp:
        paths = [Path(temp) / f"world{i}.kala" for i in range(2)]
        sizes = []
        for path in paths:
            shutil.copyfile(args.journal, path)
            command(args.exe, "--prepare-review-tail", path)
            sizes.append(path.stat().st_size)
        # writer-: the delta is published from an image of the live writer.
        for n, prefix in [(1, ""), (2, ""), (1, "shared-"), (1, "writer-"), (2, "writer-")]:
            for trial in range(1, 6):
                for mode in (["alone", "worker"] if trial % 2 else ["worker", "alone"]):
                    for path, size in zip(paths[:n], sizes):
                        reset(path, size)
                    row = command(args.exe, "--memory-review", prefix + mode, *paths[:n]).split(",")
                    if mode == "worker" and row[-1].split("+") == ["ok"] * n:
                        for path in paths[:n]:
                            with Path(str(path) + ".checkpoint.1").open("rb") as f:
                                assert f.read(8) == b"KALADL01"
                    out.writerow([n, trial, prefix + mode, *row])
                    sys.stdout.flush()


if __name__ == "__main__":
    main()
