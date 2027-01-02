"""Run examples/tour.py as a newcomer would and check its key printed numbers."""

import re
import subprocess
import sys
from pathlib import Path

import pytest

PYTHON_DIR = Path(__file__).resolve().parents[1]
TOUR = PYTHON_DIR / "examples" / "tour.py"
LAWS = PYTHON_DIR.parent / "verification" / "lean" / "Nanobook" / "Laws.lean"


@pytest.fixture(scope="module")
def output() -> str:
    proc = subprocess.run(
        [sys.executable, str(TOUR)],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return proc.stdout


def money(text: str) -> float:
    return float(text.replace("$", "").replace(",", ""))


def scene(output: str, n: int) -> str:
    parts = re.split(r"^=== Scene (\d): .* ===$", output, flags=re.M)  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.
    return dict(zip(parts[1::2], parts[2::2]))[str(n)]


def test_five_scenes_and_runtime(output: str) -> None:
    assert re.findall(r"^=== Scene (\d):", output, flags=re.M) == [  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.
        "1",
        "2",
        "3",
        "4",
        "5",
    ]
    seconds = float(re.search(r"tour finished in ([\d.]+) s", output).group(1))  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    assert seconds < 10.0


def test_scene1_backtest_numbers(output: str) -> None:
    s = scene(output, 1)
    net, gross = re.search(r"with costs:(.*?)zero cost:(.*)", s, flags=re.S).groups()  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    net_eq = money(re.search(r"final equity\s+(\$[\d,.]+)", net).group(1))  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    gross_eq = money(re.search(r"final equity\s+(\$[\d,.]+)", gross).group(1))  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    assert net_eq == pytest.approx(1_127_584.21, abs=0.01)
    assert gross_eq == pytest.approx(1_131_767.05, abs=0.01)
    assert gross_eq > net_eq  # costs reduce final equity
    assert float(re.search(r"Sharpe\s+([\d.-]+)", net).group(1)) == pytest.approx(  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
        1.22, abs=0.02
    )
    assert float(re.search(r"CAGR\s+([\d.-]+) %", net).group(1)) == pytest.approx(  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
        12.76, abs=0.1
    )
    assert float(
        re.search(r"max drawdown\s+([\d.]+) %", net).group(1)  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    ) == pytest.approx(9.88, abs=0.1)
    assert int(re.search(r"executions\s+(\d+)", net).group(1)) == 31  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    assert float(re.search(r"backtest time\s+([\d.]+) ms", net).group(1)) > 0.0  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    cost = money(re.search(r"took (\$[\d,.]+) of final equity", s).group(1))  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    assert cost == pytest.approx(gross_eq - net_eq, abs=0.02)


def test_scene2_order_book(output: str) -> None:
    s = scene(output, 2)
    assert "trade 50 @ $101.00 (aggressor: buy)" in s
    assert "trade 30 @ $102.00 (aggressor: buy)" in s
    assert "result Cancelled, filled 0, trades 0" in s
    assert "book unchanged: True; stored record: None" in s
    before = re.search(r"before: (.*)", s).group(1)  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    after = re.search(r"after:  (.*)", s).group(1)  # ty: ignore[missing-union-attribute] - The fixture text contains the required regex match.
    assert before == after == "best bid $99.00 / best ask $102.00"
    assert "result PartiallyFilled: filled 20, cancelled 80" in s
    assert "status 'cancelled', filled 20, remaining 0" in s


def test_scene3_risk_checks(output: str) -> None:
    s = scene(output, 3)
    batch_a, rest = s.split("batch B:")
    batch_b, order_c = rest.split("order C:")
    assert "FAIL" not in batch_a
    assert re.search(r"FAIL\s+Leverage\s+1\.85x > 1\.50x limit", batch_b)
    assert re.search(r"PASS\s+Short exposure", batch_b)
    assert re.search(r"FAIL\s+Short selling\s+short selling not allowed", order_c)


def test_scene4_first_rebalance_orders(output: str) -> None:
    s = scene(output, 4)
    first = s.split("period 21")[0]
    lines = re.findall(
        r"^\s+(buy|sell)\s+([\d.]+) (\w+) @ (\$[\d,.]+)\s+notional (\$[\d,.]+)",
        first,
        flags=re.M,  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.
    )
    assert lines == [
        ("buy", "3426.0000", "AAA", "$97.33", "$333,452.58"),
        ("buy", "6583.0000", "BBB", "$50.66", "$333,494.78"),
        ("buy", "1705.0000", "CCC", "$194.72", "$331,997.60"),
    ]
    total = sum(money(line[4]) for line in lines)
    assert total == pytest.approx(
        1_000_000.0, rel=0.01
    )  # three roughly equal thirds of the cash
    assert "period 21" in s


def test_scene5_lists_every_lean_law(output: str) -> None:
    s = scene(output, 5)
    assert len(re.findall(r"^\s+law\s+\d+:", s, flags=re.M)) == 11  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.
    assert "verification/lean/check.sh 0" in s
    assert "verification/lean/differential.sh 1000" in s
    if not LAWS.exists():
        pytest.skip("the Lean files are not next to python/ (installed layout)")
    assert re.findall(r"^def law(\d+) ", LAWS.read_text(), flags=re.M) == [  # noqa: FURB167 - Keep the existing regex flag spelling in the assertion.
        str(n) for n in range(1, 12)
    ]
