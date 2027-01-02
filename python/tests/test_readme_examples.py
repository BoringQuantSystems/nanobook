"""Run every Python example block in README.md exactly as printed.

Blocks are discovered by scanning ``README.md`` for fenced ``python``
blocks, in document order, so a new example is covered with no edit to this
file.

All blocks execute in one shared namespace, in order: a block that continues
an earlier one may reuse its names (for example ``nanobook`` imported by the
first block). That sharing is intentional, documented here, and not a leak
between unrelated tests.

Each block must complete without raising. Any exception is a failure: the
examples are documentation, so they must keep working as printed against the
built package.
"""

import re
from pathlib import Path
from typing import Any

README = Path(__file__).resolve().parent.parent.parent / "README.md"

_FENCE = re.compile(r"^```python\n(.*?)^```[ \t]*$", re.DOTALL | re.MULTILINE)


def _readme_python_blocks() -> list[str]:
    text = README.read_text(encoding="utf-8")
    return _FENCE.findall(text)


def test_readme_examples_run_as_printed() -> None:
    blocks = _readme_python_blocks()
    assert blocks, "no Python example found in README.md"
    namespace: dict[str, Any] = {}
    for index, block in enumerate(blocks, 1):
        try:
            exec(compile(block, f"README.md python block {index}", "exec"), namespace)  # noqa: S102 - This test intentionally executes README examples.
        except Exception as exc:
            raise AssertionError(
                f"README example block {index} failed with {type(exc).__name__}: {exc}\n"
                f"--- block {index} ---\n{block}\n--- end block {index} ---"
            ) from exc
