"""Optional Linux CPU pressure over an experiment. No process list or IDs."""
from pathlib import Path
import time


def sample():
    try:
        line=Path('/proc/pressure/cpu').read_text().splitlines()[0]
        if not line.startswith('some '):
            return None
        return time.monotonic_ns()//1000,int(line.split('total=')[1])
    except (OSError,IndexError,ValueError):
        return None


def elapsed(start):
    stop=sample()
    if not start or not stop or stop[0]<=start[0] or stop[1]<start[1]:
        return None
    return round(100*(stop[1]-start[1])/(stop[0]-start[0]),2)
