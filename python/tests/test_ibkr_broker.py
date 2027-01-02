"""The IBKR broker of the package against a simulated gateway on 127.0.0.1.

No test here can reach a real or paper gateway: each one connects to the port of
a server that it started itself.
"""

import json
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

import nanobook
import pytest

GATEWAY = Path(__file__).with_name("simulated_gateway.py")
CLIENT_ID = 7


@contextmanager
def connected(behaviour):
    """A connected broker, and a list that gets the requests at the end."""
    server = subprocess.Popen(
        [sys.executable, str(GATEWAY), behaviour], stdout=subprocess.PIPE, text=True
    )
    requests = []
    try:
        port = int(server.stdout.readline())  # ty: ignore[missing-union-attribute] - The test setup supplies this optional value.
        broker = nanobook.IbkrBroker("127.0.0.1", port, CLIENT_ID)
        broker.connect()
        yield broker, requests
        broker.disconnect()
        output, _ = server.communicate(timeout=30)
        requests.extend(json.loads(output))
    finally:
        server.kill()
        server.communicate()


def buy_100(broker):
    return broker.submit_order(
        "AAPL", "buy", 100, "limit", limit_price_cents=5_050, client_order_id="run-1"
    )


def status_when(broker, order_id, state):
    """The status of the order, as soon as it has ``state``."""
    deadline = time.monotonic() + 10
    while (status := broker.order_status(order_id))["status"] != state:
        assert time.monotonic() < deadline, status
        time.sleep(0.02)
    return status


def test_the_status_of_an_order_comes_from_the_broker() -> None:
    with connected("fills") as (broker, requests):
        order_id = buy_100(broker)
        status = status_when(broker, order_id, "Filled")
    assert status["filled_quantity"] == 100
    assert status["remaining_quantity"] == 0
    assert status["avg_fill_price_cents"] == 5_050
    placed = [request for request in requests if request[0] == "3"]
    assert len(placed) == 1
    assert placed[0][16:20] == ["BUY", "100", "LMT", "50.5"]


def test_a_refused_order_is_rejected() -> None:
    with connected("refuses") as (broker, _):
        status = status_when(broker, buy_100(broker), "Rejected")
    assert status["filled_quantity"] == 0


def test_a_refused_order_is_rejected_when_the_question_comes_late() -> None:
    with connected("refuses") as (broker, _):
        order_id = buy_100(broker)
        time.sleep(0.5)  # Both reports wait together when the question comes.
        status_when(broker, order_id, "Rejected")


def test_a_cancel_returns_when_the_broker_confirms_it() -> None:
    with connected("confirms_cancels_late") as (broker, _):
        order_id = buy_100(broker)
        broker.cancel_order(order_id)
        assert broker.order_status(order_id)["status"] == "Cancelled"


def test_a_cancel_without_an_answer_is_an_error() -> None:
    with connected("ignores_cancels") as (broker, _):
        order_id = buy_100(broker)
        with pytest.raises(RuntimeError, match="may still be live"):
            broker.cancel_order(order_id)


def test_no_order_goes_out_after_the_gateway_lost_the_servers() -> None:
    with connected("loses_the_servers") as (broker, requests):
        order_id = buy_100(broker)
        deadline = time.monotonic() + 10
        while True:
            try:
                broker.order_status(order_id)
            except RuntimeError:
                break
            assert time.monotonic() < deadline
            time.sleep(0.02)
        with pytest.raises(RuntimeError, match="connection error"):
            buy_100(broker)
    assert [request[0] for request in requests].count("3") == 1


def test_an_order_without_a_quantity_is_not_sent() -> None:
    with connected("fills") as (broker, requests):  # noqa: SIM117 - Keep the existing context manager nesting in this test.
        with pytest.raises(RuntimeError, match="order error"):
            broker.submit_order("AAPL", "buy", 0, "limit", limit_price_cents=5_050)
    assert all(request[0] != "3" for request in requests)


def test_no_order_goes_out_for_a_login_with_two_accounts() -> None:
    with (
        connected("has_two_accounts") as (broker, requests),
        pytest.raises(RuntimeError, match="2 accounts"),
    ):
        buy_100(broker)
    assert all(request[0] != "3" for request in requests)


def test_positions_of_two_accounts_are_an_error() -> None:
    with (
        connected("has_two_accounts") as (broker, requests),
        pytest.raises(RuntimeError, match="2 accounts"),
    ):
        broker.positions()
    assert all(request[0] != "61" for request in requests)
