import os
import subprocess
import sys
import time

# Starts a child that outlives it, writes the child's pid to argv[1], then fails or waits.
child = subprocess.Popen(["sleep", "300"], start_new_session=True)
with open(sys.argv[1], "w") as f:
    f.write(str(child.pid))
if len(sys.argv) > 2 and sys.argv[2] == "wait":
    time.sleep(300)
sys.exit(1)
