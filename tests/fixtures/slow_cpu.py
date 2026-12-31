import sys
import time

wall = time.monotonic()
cpu = time.process_time()
while time.process_time() - cpu < 0.03:
    pass
took = time.monotonic() - wall
if took > 0.24:
    print(f"30 ms of work took {took * 1000:.0f} ms, over the 240 ms limit", file=sys.stderr)
    sys.exit(1)
