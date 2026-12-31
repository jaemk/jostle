import os
import sys

# Prints the other children of its parent (the busy programs), then fails so that the
# output is shown.
me = os.getpid()
parent = os.getppid()
found = []
for name in os.listdir("/proc"):
    if not name.isdigit() or int(name) == me:
        continue
    try:
        with open(f"/proc/{name}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
    except OSError:
        continue
    if int(fields[1]) == parent:
        found.append(name)
print("siblings:", " ".join(found))
sys.exit(1)
