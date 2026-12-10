"""Matched 400-commit trials on disposable ext4 copies of two test worlds."""
import argparse
import csv
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("exe", type=Path)
parser.add_argument("large", type=Path)
parser.add_argument("--scratch", required=True)
args = parser.parse_args()
out = csv.writer(sys.stdout, lineterminator="\n")
out.writerow("world,trial,mode,commits,publications,status,p50_us,p95_us,max_us".split(","))
with tempfile.TemporaryDirectory(dir=args.scratch) as scratch:
    for name in ("campaign", "large"):
        path = Path(scratch) / (name + ".kala")
        if name == "large":
            shutil.copyfile(args.large, path)
        else:
            subprocess.run([args.exe, "--campaign-journal", path], check=True)
        subprocess.run([args.exe, "--prepare-review-tail", path], check=True)
        size = path.stat().st_size
        for trial in range(1, 8):
            for mode in (["worker", "alone"] if trial % 2 else ["alone", "worker"]):
                # Preserve the base's inode binding and restore its exact tail.
                with path.open("r+b") as f:
                    f.truncate(size)
                Path(str(path) + ".checkpoint.1").unlink(missing_ok=True)
                row = subprocess.check_output([args.exe, "--writer-review", mode, path], text=True)
                out.writerow([name, trial, mode, *row.strip().split(",")])
                sys.stdout.flush()
        if name == "large":
            diagnostic = subprocess.check_output([args.exe, "--writer-review", "lock-diagnostic", path], text=True)
            print(diagnostic.strip(), file=sys.stderr)
