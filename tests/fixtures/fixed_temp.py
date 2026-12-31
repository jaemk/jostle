import os
import sys
import time

# Makes a temporary file under a fixed name. A second copy at the same time fails.
path = os.path.join(os.environ.get("TMPDIR", "/tmp"), "jostle-fixture-fixed-temp")
try:
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
except FileExistsError:
    print(f"{path} exists already", file=sys.stderr)
    sys.exit(1)
time.sleep(0.3)
os.close(fd)
os.unlink(path)
