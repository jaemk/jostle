import socket
import sys
import threading

# A client that waits 50 ms for the answer of a server on this machine.
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)


def serve():
    conn, _ = server.accept()
    conn.recv(16)
    conn.sendall(b"pong")
    conn.close()


threading.Thread(target=serve, daemon=True).start()
client = socket.create_connection(server.getsockname(), timeout=5)
client.sendall(b"ping")
client.settimeout(0.05)
try:
    client.recv(16)
except TimeoutError:
    print("no answer within 50 ms", file=sys.stderr)
    sys.exit(1)
