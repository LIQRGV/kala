"""Where commit time goes with and without the delta worker, by phase.

Paired 400-commit trials on a disposable copy of the large world, as run.py,
through the cold_open example's `--writer-review {worker,alone}-phases`
modes. Writes every commit and worker row to --raw and prints a summary:
per-phase percentiles for both arms, then the slow commits of the worker
arm grouped by what the worker was doing and by the phase that took longest.
"""
import argparse
import collections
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
parser.add_argument("--raw", type=Path, required=True)
parser.add_argument("--trials", type=int, default=7)
parser.add_argument(
    "--worker-mode",
    choices=("reader", "writer-delta"),
    default="reader",
    help="reader opens a read-only handle per cycle; writer-delta publishes from the live writer",
)
args = parser.parse_args()
worker_flag = "writer-delta-phases" if args.worker_mode == "writer-delta" else "worker-phases"

WRITER = ["TurnWait", "LockPoll", "Append", "Sync"]
rows = []
with tempfile.TemporaryDirectory(dir=args.scratch) as scratch:
    path = Path(scratch) / "large.kala"
    shutil.copyfile(args.large, path)
    subprocess.run([args.exe, "--prepare-review-tail", path], check=True)
    size = path.stat().st_size
    for trial in range(1, args.trials + 1):
        for mode in ["worker", "alone"] if trial % 2 else ["alone", "worker"]:
            with path.open("r+b") as f:
                f.truncate(size)
            Path(str(path) + ".checkpoint.1").unlink(missing_ok=True)
            flag = worker_flag if mode == "worker" else "alone-phases"
            text = subprocess.check_output(
                [args.exe, "--writer-review", flag, path], text=True
            )
            for row in csv.DictReader(text.splitlines()):
                rows.append({"trial": trial, "mode": mode, **row})

with args.raw.open("w", newline="") as f:
    out = csv.DictWriter(f, fieldnames=list(rows[0]), lineterminator="\n")
    out.writeheader()
    out.writerows(rows)


def pct(values, p):
    values = sorted(values)
    return values[-(-p * len(values) // 100) - 1]


commits = [r for r in rows if r["row"] == "commit"]
print("| Arm | Measure | p50 µs | p95 µs | max µs |")
print("| --- | --- | ---: | ---: | ---: |")
for mode in ("alone", "worker"):
    mine = [r for r in commits if r["mode"] == mode]
    for column in ["total_us", *WRITER]:
        values = [int(r[column]) for r in mine]
        print(f"| {mode} | {column} | {pct(values, 50)} | {pct(values, 95)} | {max(values)} |")

print()
print("| Trial | Alone p95 µs | Worker p95 µs | Ratio |")
print("| ---: | ---: | ---: | ---: |")
for trial in range(1, args.trials + 1):
    p95 = {
        mode: pct([int(r["total_us"]) for r in commits if r["mode"] == mode and r["trial"] == trial], 95)
        for mode in ("alone", "worker")
    }
    print(f"| {trial} | {p95['alone']} | {p95['worker']} | {p95['worker'] / p95['alone']:.2f} |")

limit = 1.5 * pct([int(r["total_us"]) for r in commits if r["mode"] == "alone"], 95)
slow = [r for r in commits if r["mode"] == "worker" and int(r["total_us"]) > limit]
groups = collections.Counter(
    (r["kind"], max(WRITER, key=lambda c: int(r[c]))) for r in slow
)
print()
print(f"Worker-arm commits over 1.5x the alone p95 ({limit:.0f} µs): {len(slow)} of "
      f"{sum(r['mode'] == 'worker' for r in commits)}")
print()
print("| Worker activity during the commit | Longest writer phase | Commits |")
print("| --- | --- | ---: |")
for (kind, phase), count in groups.most_common():
    print(f"| {kind} | {phase} | {count} |")

workers = [r for r in rows if r["row"] == "worker"]
print()
print("| Worker activity | Count | Median µs | Max µs |")
print("| --- | ---: | ---: | ---: |")
for kind in sorted({r["kind"] for r in workers}):
    values = [int(r["total_us"]) for r in workers if r["kind"] == kind]
    print(f"| {kind} | {len(values)} | {pct(values, 50)} | {max(values)} |")
