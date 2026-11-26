#!/usr/bin/env python3
"""Writes hooks/hooks-config/src/stock_files.rs from an original game install: the game's own
files under SYSTEM (its top level and UMDs/) of the kinds the add-on's file check looks at
(hooks_config::game_files::is_other), by name and size. Names and sizes only, never the files.

  scripts/stock-files.py <the game's SYSTEM folder> [build label] > hooks/hooks-config/src/stock_files.rs

The files the check hashes (game_files::CORE) are left out: their hashes are checked instead.
"""
import os
import re
import sys

EXTS = (".exe", ".dll", ".asi", ".ini", ".u", ".umd", ".upk", ".ass", ".asstrm")


def core_names():
    src = open(os.path.join(os.path.dirname(__file__), "..", "hooks", "hooks-config", "src", "game_files.rs")).read()
    block = src[src.index("pub const CORE"):]
    block = block[: block.index("];")]
    return {n.lower() for n in re.findall(r'"([^"]+)"', block)}


def main():
    system = sys.argv[1]
    label = sys.argv[2] if len(sys.argv) > 2 else "SC6_pcbranch_V2425.0"
    core = core_names()
    rows = []
    for sub in ("", "UMDs/"):
        folder = os.path.join(system, sub)
        for name in os.listdir(folder):
            path = os.path.join(folder, name)
            if not os.path.isfile(path):
                continue
            rel = sub + name
            # uplay_r1_loader.dll is 5th Echelon's add-on (or whatever stands in for Ubisoft's):
            # the check never names it.
            if not rel.lower().endswith(EXTS) or rel.lower() in core or rel.lower() == "uplay_r1_loader.dll":
                continue
            rows.append((rel, os.path.getsize(path)))
    rows.sort(key=lambda r: r[0].lower())
    out = sys.stdout
    out.write("//! The game's own files under SYSTEM that the add-on's file check would otherwise name as\n")
    out.write("//! changing the game (game_files::is_other), by name and size: a file named here with its\n")
    out.write(f"//! original size is the game's own. From an original install ({label}), by\n")
    out.write("//! scripts/stock-files.py: names and sizes only. Sorted by name, case-insensitively.\n\n")
    out.write(f"/// {len(rows)} files.\n")
    out.write("pub const STOCK: &[(&str, u64)] = &[\n")
    for rel, size in rows:
        out.write(f'    ("{rel}", {size}),\n')
    out.write("];\n")


main()
