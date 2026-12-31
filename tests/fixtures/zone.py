import sys
import time

now = time.time()
local = time.strftime("%H", time.localtime(now))
utc = time.strftime("%H", time.gmtime(now))
if local != utc:
    print(f"local hour {local} is not the UTC hour {utc}", file=sys.stderr)
    sys.exit(1)
