"""A test that assumes a worker thread is ready within 20 ms. It passes on a quiet machine."""

import sys
import threading
import time

ready = threading.Event()


def work():
    time.sleep(0.001)
    ready.set()


start = time.monotonic()
threading.Thread(target=work).start()
ready.wait()
waited = time.monotonic() - start
if waited > 0.02:
    print(f"worker not ready after {waited * 1000:.0f} ms", file=sys.stderr)
    sys.exit(1)
