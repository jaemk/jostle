import os
import sys

# Fails on every third start under the same time zone setting, counted in the file named by
# argv[1]. Plain runs and runs under the zone condition fail equally often, as if by chance.
path = sys.argv[1] + "." + os.environ.get("TZ", "none").replace("/", "-")
try:
    with open(path) as f:
        count = int(f.read() or 0)
except FileNotFoundError:
    count = 0
count += 1
with open(path, "w") as f:
    f.write(str(count))
if count % 3 == 0:
    print("random failure 7", file=sys.stderr)
    sys.exit(1)
