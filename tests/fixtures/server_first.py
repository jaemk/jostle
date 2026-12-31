import os
import socket
import sys
import tempfile
import threading
import time

# A server that sets itself up in a thread (a few files, some work) before it listens, and a
# client that connects after 50 ms whether the server is listening or not.
listening = socket.socket()
listening.bind(("127.0.0.1", 0))
port = listening.getsockname()[1]
listening.close()
scratch = tempfile.mkdtemp(prefix="jostle-fixture-")


def serve():
    spent = time.process_time()
    while time.process_time() - spent < 0.004:
        pass
    for i in range(10):
        with open(os.path.join(scratch, f"state-{i}"), "w") as f:
            f.write("x")
    server = socket.socket()
    server.bind(("127.0.0.1", port))
    server.listen(1)
    time.sleep(0.2)
    server.close()


threading.Thread(target=serve, daemon=True).start()
time.sleep(0.05)
code = 0
try:
    socket.create_connection(("127.0.0.1", port), timeout=1).close()
except OSError as e:
    print(f"the server was not listening after 50 ms: {e.strerror}", file=sys.stderr)
    code = 1
time.sleep(0.25)
for name in os.listdir(scratch):
    os.unlink(os.path.join(scratch, name))
os.rmdir(scratch)
sys.exit(code)
