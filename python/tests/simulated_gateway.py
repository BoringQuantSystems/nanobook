"""A server on 127.0.0.1 that speaks the TWS protocol to one client.

Run as ``python simulated_gateway.py <behaviour>``. It prints its port, then
serves one connection. When that ends, it prints the requests of the client as
JSON. No TWS, no IB Gateway and no account is involved. The messages have the
layout of server version 164, as in ``broker/tests/ibkr_gateway.rs``.

It is a program of its own, because a call of the broker keeps the other Python
threads waiting until it returns.
"""

import json
import socket
import struct
import sys
import time

CLIENT_ID = 7
FIRST_ID = 101

START, PLACE, CANCEL, POSITIONS, ACCOUNTS = "71", "3", "4", "61", "17"


class Gateway:
    def __init__(self, connection):
        self.connection = connection

    def _exactly(self, size):
        data = b""
        while len(data) < size:
            part = self.connection.recv(size - len(data))
            if not part:
                raise ConnectionError
            data += part
        return data

    def read(self):
        (size,) = struct.unpack(">I", self._exactly(4))
        return self._exactly(size).decode().split("\0")

    def send(self, message):
        """Send one message. ``|`` separates the fields."""
        body = message.replace("|", "\0").encode()
        self.connection.sendall(struct.pack(">I", len(body)) + body)

    def status(self, order_id, status, filled, remaining):
        price = "50.5" if filled else "0"
        perm = CLIENT_ID * 100_000 + order_id
        self.send(
            f"3|{order_id}|{status}|{filled}|{remaining}|{price}|{perm}|0|{price}|{CLIENT_ID}||0|"
        )

    def execution(self, order_id, shares):
        perm = CLIENT_ID * 100_000 + order_id
        self.send(
            f"11|-1|{order_id}|1|AAPL|STK||0.0|||ISLAND|USD|AAPL|NMS|e1.01.01|"
            f"20260102  12:04:56|DU1|ISLAND|BOT|{shares}|50.5|{perm}|{CLIENT_ID}|0|"
            f"{shares}|50.5|run-1||||2|"
        )
        self.send("59|1|e1.01.01|1.0|USD||||")

    def position(self, account):
        self.send(f"61|3|{account}|265598|AAPL|STK||0.0|||SMART|USD|AAPL|NMS|10|50.5|")


def fills(gateway, request):
    if request[0] == PLACE:
        order_id = int(request[1])
        gateway.status(order_id, "Submitted", 0, 100)
        gateway.execution(order_id, 100)
        gateway.status(order_id, "Filled", 100, 0)


def refuses(gateway, request):
    if request[0] == PLACE:
        order_id = int(request[1])
        gateway.send(f"4|2|{order_id}|201|Order rejected - reason: no funds||")
        gateway.status(order_id, "Inactive", 0, 100)


def confirms_cancels_late(gateway, request):
    if request[0] == PLACE:
        gateway.status(int(request[1]), "Submitted", 0, 100)
    elif request[0] == CANCEL:
        time.sleep(0.5)
        gateway.status(int(request[2]), "Cancelled", 0, 100)


def ignores_cancels(gateway, request):
    if request[0] == PLACE:
        gateway.status(int(request[1]), "Submitted", 0, 100)


def loses_the_servers(gateway, request):
    if request[0] == PLACE:
        gateway.status(int(request[1]), "Submitted", 0, 100)
        gateway.send("4|2|-1|1100|Connectivity has been lost||")


def has_two_accounts(gateway, request):
    if request[0] == POSITIONS:
        gateway.position("DU1")
        gateway.position("DU2")
        gateway.send("62|1|")


BEHAVIOURS = {
    behaviour.__name__: behaviour
    for behaviour in (
        fills,
        refuses,
        confirms_cancels_late,
        ignores_cancels,
        loses_the_servers,
        has_two_accounts,
    )
}


def main():
    behaviour = BEHAVIOURS[sys.argv[1]]
    accounts = "DU1,DU2" if behaviour is has_two_accounts else "DU1"
    with socket.create_server(("127.0.0.1", 0)) as listener:
        listener.settimeout(30)
        print(listener.getsockname()[1], flush=True)
        connection, _ = listener.accept()
    connection.settimeout(60)
    gateway = Gateway(connection)
    requests = []
    try:
        gateway._exactly(4)  # "API" and a zero
        gateway.read()  # the version range
        gateway.send("164|20260102 12:00:00 EST|")
        while True:
            request = gateway.read()
            if request[0] == START:
                gateway.send(f"9|1|{FIRST_ID}|")
                gateway.send(f"15|1|{accounts}|")
            elif request[0] == ACCOUNTS:
                gateway.send(f"15|1|{accounts}|")
            else:
                requests.append(request)
                behaviour(gateway, request)
    except OSError:
        pass  # the client left
    print(json.dumps(requests), flush=True)


if __name__ == "__main__":
    main()
