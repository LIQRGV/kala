"""Profile an existing verified large full checkpoint on Linux ext4."""
import argparse
import csv
import ctypes
import mmap
import os
from pathlib import Path
import subprocess
import sys

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("baseline")
parser.add_argument("ordinary")
parser.add_argument("profiled")
parser.add_argument("journal", type=Path)
args = parser.parse_args()
files = [args.journal, Path(str(args.journal) + ".checkpoint.0")]
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow("trial cache binary journal_pages_pct payload_pages_pct open_us verify_us journal_read_us journal_hash_loop_us payload_read_us payload_hash_loop_us catalog_us indexes_us chains_entries_us".split())


def prepare(path, warm):
    with path.open("rb") as f:
        os.fsync(f.fileno())
        if warm:
            while f.read(1024 * 1024):
                pass
        else:
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_COPY) as mapping:
            pages = (len(mapping) + mmap.PAGESIZE - 1) // mmap.PAGESIZE
            status = (ctypes.c_ubyte * pages)()
            addr = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(len(mapping)), status):
                raise OSError(ctypes.get_errno(), "mincore")
            pct = 100 * sum(b & 1 for b in status) / pages
            if (warm and pct < 99) or (not warm and pct > 1):
                raise RuntimeError(f"unexpected page residency {path}: {pct}")
            return round(pct, 2)


for trial in range(1, 10):
    for warm in ([True, False] if trial % 2 else [False, True]):
        order = ["ordinary", "baseline", "profiled"]
        start = trial % 3
        for mode in order[start:] + order[:start]:
            residency = [prepare(path, warm) for path in files]
            p = subprocess.run([getattr(args, mode), "--checkpoint-sample", "open", args.journal, "0"],
                               capture_output=True, text=True, check=True)
            replay, total, *_ = p.stdout.strip().split(",")
            assert replay == "0", "checkpoint fallback"
            phases = []
            if mode == "profiled":
                hashes = {}
                for row in csv.reader(p.stderr.splitlines()):
                    if row[0] == "hash":
                        _, offset, _, elapsed, read = row
                        hashes[int(offset) == 0] = [int(read), int(elapsed) - int(read)]
                    elif row[0] == "phases":
                        verify, *decode = row[1:]
                phases = [verify, *hashes[True], *hashes[False], *decode]
            writer.writerow([trial, "warm" if warm else "evicted", mode, *residency, total, *(phases or [""]*8)])
