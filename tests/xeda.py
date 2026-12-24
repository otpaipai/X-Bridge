#!/usr/bin/env python3
"""Optional interop with the user's separately built Xpra EDA codec."""
from pathlib import Path
import argparse
import os
import random
import subprocess as sp
import sys

from summarize import require

ROOT = Path(__file__).resolve().parents[1]
VECTORS = ROOT/'target/release/examples/vectors'


def convert(mode, width, height, data):
    return sp.check_output([VECTORS,mode,str(width),str(height)], input=data, timeout=5)


def sample(width, height, colors):
    rng = random.Random(1047+colors)
    table = [bytes((i%256, i//256, (7*i)%256,255)) for i in range(colors)]
    return b''.join(rng.choice(table) for _ in range(width*height))


def main():
    p=argparse.ArgumentParser()
    p.add_argument('--xpra',type=Path,default=ROOT.parent/'xpra')
    path=p.parse_args().xpra.resolve()
    sys.dont_write_bytecode=True
    sys.path.insert(0,os.fspath(path))
    from xpra.codecs.eda import codec
    require(Path(codec.__file__).resolve().is_relative_to(path),'unexpected reference build')
    print('external decoder', codec.get_version())
    outgoing=0
    incoming=0
    for count,mode in [(1,0),(2,1),(3,5),(4,5),(5,6),(16,6),(17,2),(256,2)]:
        for w,h in [(64,64),(135,69),(65,97)]:
            data=sample(w,h,count)
            compressed=convert('encode',w,h,data)
            require(compressed[14]==mode,('tile type',count,w,h,compressed[14]))
            decoded=codec.decode_frame(compressed)
            require(decoded==(data,w,h,w*4,'BGRX'),('reference decode',count,w,h))
            require(convert('decode',w,h,compressed)==data,'roundtrip')
            outgoing+=1
        # Random samples avoid tile-local LZ4, which the X-Bridge subset
        # omits. Only test modes actually emitted by the reference encoder.
        data=sample(64,64,count)
        other=codec.encode_frame(data,64,64,256,'BGRX',64,False,2)
        if other[14] in (0,1,5,6,2):
            flag = 14+1+4*count+(count>2)
            if other[14]==0 or (other[14]==mode and other[flag]==0):
                require(convert('decode',64,64,other)==data,('external vector',count))
                incoming+=1
    # The first tile has more than 256 colors. Its neighbor is a solid.
    a=sample(64,64,1024)
    b=sample(64,64,1)
    raw=b''.join(a[i:i+256]+b[i:i+256] for i in range(0,len(a),256))
    mixed=convert('encode',128,64,raw)
    require(mixed[14]==4 and codec.decode_frame(mixed)[0]==raw,'mixed raw and solid')
    require(incoming>=4,'too few reverse test vectors')
    print('X-Bridge -> Xpra',outgoing+1,'Xpra -> X-Bridge',incoming)


if __name__=='__main__':
    main()
