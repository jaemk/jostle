import os
import sys
import tempfile
import time

# Fails when five new files take less than 100 ms, which only a held back disk makes pass
# at 30 ms per open. Prints the time.
d = tempfile.mkdtemp(prefix="jostle-opens-")
start = time.monotonic()
for i in range(5):
    open(os.path.join(d, str(i)), "w").close()
took = time.monotonic() - start
print(f"took {took * 1000:.0f} ms")
sys.exit(0 if took >= 0.1 else 1)
