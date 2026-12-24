#!/usr/bin/env python3
"""Paced capture-only cost. No reference readbacks, network or presentation."""
import argparse
from pathlib import Path
from capture import run, BUILD


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--out', type=Path, default=BUILD/'timings')
    parser.add_argument('--rounds', type=int, default=5)
    args = parser.parse_args()
    if not 1 <= args.rounds <= 30:
        parser.error("invalid number of rounds")
    # 120 scheduled XMoveWindow requests/s. For each geometry discard 600
    # requests (5s), then measure 1800 (15s) in every independent process.
    for i in range(args.rounds):
        modes = ['stock', 'probe', 'pixels']
        modes = modes[i%3:] + modes[:i%3]
        if i % 2:
            modes.reverse()
        for mode in modes:
            path = args.out / f'run-{i+1:02}'
            rows = run(path, 'perf', mode, repeats=300, hz=120)
            if any(r.get('flags', 0) & 1 for r in rows[1:]):
                raise RuntimeError(f"unexpected reset in {path}")


if __name__ == '__main__':
    main()
