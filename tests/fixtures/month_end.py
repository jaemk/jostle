import datetime
import sys

# Fails in the first and the last minute of a month.
now = datetime.datetime.now()
first = now.day == 1 and now.hour == 0 and now.minute == 0
last = now.day >= 28 and now.hour == 23 and now.minute == 59
if first or last:
    print(f"it is {now:%Y-%m-%d %H:%M:%S}, at the turn of a month", file=sys.stderr)
    sys.exit(1)
