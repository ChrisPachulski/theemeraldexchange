"""Runs scripts/encoder-bench/tests under the scripts-wide unittest discovery.

CI runs `python3 -m unittest discover -s scripts -p 'test_*.py'`, which does
not descend into `encoder-bench/` (not an importable package name), so this
module hands its tests over through the load_tests protocol.
"""
import os
import sys
import unittest

BENCH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "encoder-bench")


def load_tests(loader, standard_tests, pattern):
    if BENCH not in sys.path:
        sys.path.insert(0, BENCH)
    return unittest.TestLoader().discover(
        os.path.join(BENCH, "tests"), pattern="test_*.py", top_level_dir=BENCH
    )
