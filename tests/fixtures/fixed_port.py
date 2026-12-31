import socket
import sys
import time

# Listens on a port that is written into the program. A second copy at the same time fails.
server = socket.socket()
try:
    server.bind(("127.0.0.1", 38417))
except OSError as e:
    print(f"can't listen on port 38417: {e.strerror}", file=sys.stderr)
    sys.exit(1)
server.listen(1)
time.sleep(0.3)
server.close()
