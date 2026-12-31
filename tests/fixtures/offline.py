import socket
import sys

server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)
local = socket.socket()
local.connect(server.getsockname())
print("loopback ok")

remote = socket.socket()
remote.settimeout(0.5)
try:
    remote.connect(("192.0.2.1", 80))
except OSError as e:
    print(f"remote: {e.strerror}")
    sys.exit(1)
