#!/usr/bin/env python3
"""Ensure the oracle actually catches corruption, including the first pixel."""
import json
from pathlib import Path
import shutil
import subprocess as sp
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / 'build'
SOURCE = BUILD / 'traces/suite'
REPLAY = ROOT / 'target/release/xb-replay'


def main():
    with tempfile.TemporaryDirectory(dir=BUILD) as temp:
        base = Path(temp)
        probe = base / 'probe'
        probe.mkdir()
        (base / 'stock').symlink_to(SOURCE / 'stock')
        rows = json.loads((SOURCE / 'probe/frames.json').read_text())[:2]
        (probe / 'frames.json').write_text(json.dumps(rows))
        for name in ['000001.cap', '000002.cap']:
            shutil.copyfile(SOURCE / 'probe' / name, probe / name)
        path = probe / '000002.cap'
        data = bytearray(path.read_bytes())
        data[128 + 44] ^= 1  # one bit in the first Fill's blue channel
        path.write_bytes(data)
        result = sp.run([REPLAY, base, 'probe'], capture_output=True, text=True)
        if not result.returncode or "pixel check failed" not in result.stderr:
            raise RuntimeError('deliberately corrupted fill was not detected')
        diff = json.loads((probe / 'failure.json').read_text())['pixels']
        first = diff['first']
        if (first['x'], first['y'], diff['different']) != (97, 51, 423*290 - 176*146):
            raise RuntimeError(f"wrong first pixel or area: {diff}")
        sp.run([REPLAY, probe / 'repro.xbr'], check=True)
        replayed = (probe / 'repro.bgra').read_bytes()
        offset = (first['y']*1920+first['x'])*4
        if list(replayed[offset:offset+4]) != first['actual']:
            raise RuntimeError("standalone replay did not reproduce the mismatch")
        print("intentional corruption detected and reproduced", diff)
        (BUILD / 'negative.json').write_text(json.dumps(diff, indent=2)+'\n')


if __name__ == '__main__':
    main()
