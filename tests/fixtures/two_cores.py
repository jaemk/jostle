import os
import sys

# Assumes that the work can go on two CPUs.
usable = len(os.sched_getaffinity(0))
if usable < 2:
    print(f"expected at least 2 CPUs, got {usable}", file=sys.stderr)
    sys.exit(1)
