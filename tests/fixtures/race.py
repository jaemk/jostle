import sys
import threading
import time

ready = threading.Event()


def produce():
    time.sleep(0.001)
    ready.set()


worker = threading.Thread(target=produce)
start = time.monotonic()
worker.start()
ready.wait()
waited = time.monotonic() - start
worker.join()
if waited > 0.06:
    print(f"expected the worker within 60 ms, waited {waited * 1000:.0f} ms", file=sys.stderr)
    sys.exit(1)
