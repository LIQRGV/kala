"""Extra arms beside research/open-performance/memory/run.py: full rotation,
a delta right after a rotation, and a larger tail. Private copies only."""
import argparse, csv, shutil, subprocess, sys, tempfile
from pathlib import Path


def command(exe, *args):
    return subprocess.check_output([exe, *args], text=True).strip()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("exe", type=Path)
    p.add_argument("journal", type=Path)
    p.add_argument("--scratch", required=True)
    p.add_argument("--tail", default="1000")
    p.add_argument("--modes", default="worker,full-worker,rotated-worker")
    p.add_argument("--trials", type=int, default=5)
    args = p.parse_args()
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow("tail,worlds,trial,mode,steady_pss_kib,peak_pss_kib,samples,commits,status,slot0,slot1".split(","))
    with tempfile.TemporaryDirectory(dir=args.scratch) as temp:
        temp = Path(temp)
        paths = [temp / f"world{i}.kala" for i in range(2)]
        for path in paths:
            shutil.copyfile(args.journal, path)
            command(args.exe, "--prepare-review-tail", path, args.tail)
            shutil.copyfile(path, str(path) + ".keep")
            shutil.copyfile(str(path) + ".checkpoint.0", str(path) + ".keep.0")
        for n in (1, 2):
            for trial in range(1, args.trials + 1):
                modes = ["alone"] + args.modes.split(",")
                if trial % 2 == 0:
                    modes.reverse()
                for mode in modes:
                    for path in paths[:n]:
                        shutil.copyfile(str(path) + ".keep", path)
                        Path(str(path) + ".checkpoint.1").unlink(missing_ok=True)
                        Path(str(path) + ".checkpoint.0").unlink(missing_ok=True)
                        shutil.copyfile(str(path) + ".keep.0", str(path) + ".checkpoint.0")
                        Path(str(path) + ".checkpoint.0").chmod(0o600)
                    row = command(args.exe, "--memory-review", mode, *map(str, paths[:n])).split(",")
                    magic = []
                    for slot in (0, 1):
                        f = Path(str(paths[0]) + f".checkpoint.{slot}")
                        magic.append(f.open("rb").read(8).decode() if f.exists() else "")
                    out.writerow([args.tail, n, trial, mode, *row, *magic])
                    sys.stdout.flush()


if __name__ == "__main__":
    main()
