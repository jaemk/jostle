import os
import sys
import tempfile
import time

path = os.path.join(tempfile.mkdtemp(prefix="jostle-toctou-"), "data")
with open(path, "w") as f:
    f.write("x" * 100)

if os.fork() == 0:
    time.sleep(0.01)
    os.truncate(path, 0)
    os._exit(0)

size = os.stat(path).st_size
with open(path) as f:
    got = len(f.read())
os.wait()
if got != size:
    print(f"file changed between stat and read: {size} bytes, then {got}", file=sys.stderr)
    sys.exit(1)
