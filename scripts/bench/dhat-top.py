#!/usr/bin/env python3
"""Summarises a dhat-heap.json: top allocation sites by total bytes and by bytes live at peak.

Usage: dhat-top.py dhat-heap.json [top_n]
"""
import json
import sys

# Frames that only say "an allocation happened"; the interesting caller is the first frame after them.
ALLOCATOR_NOISE = (
    "dhat::", "alloc::alloc", "alloc::raw_vec", "alloc::vec", "alloc::string", "alloc::boxed",
    "alloc::slice", "alloc::str", "alloc::collections", "alloc::sync", "alloc::fmt",
    "__rust_", "core::ptr", "core::alloc", "<alloc::", "<dhat::", "std::alloc", "[root]",
    "hashbrown", "<std::collections", "<core::", "core::iter", "<T as ", "<I as ", "<F as ",
)


def site(frames, depth=4):
    interesting = [f for f in frames if not f.lstrip("0123456789abcdefx: ").startswith(ALLOCATOR_NOISE)]
    return " <- ".join(f.split(": ", 1)[-1][:90] for f in interesting[:depth]) or "(unknown)"


def main():
    path = sys.argv[1]
    top_n = int(sys.argv[2]) if len(sys.argv) > 2 else 10
    data = json.load(open(path))
    frames_table = data["ftbl"]
    points = data["pps"]
    total_bytes = sum(p["tb"] for p in points)
    total_blocks = sum(p["tbk"] for p in points)
    print(f"total allocated: {total_bytes / 1024:.0f} KiB in {total_blocks} blocks")
    for label, key, blocks_key in (
        ("by total bytes allocated", "tb", "tbk"),
        ("by bytes live at peak (t-gmax)", "gb", "gbk"),
    ):
        print(f"\nTop {top_n} sites {label}:")
        ranked = sorted(points, key=lambda p: p[key], reverse=True)[:top_n]
        for rank, p in enumerate(ranked, 1):
            frames = [frames_table[i] for i in p["fs"]]
            print(f"{rank:2}. {p[key] / 1024:9.1f} KiB {p[blocks_key]:8} blocks  {site(frames)}")


if __name__ == "__main__":
    main()
