#!/usr/bin/env python3
"""Encoder bench entry point. See README.md in this directory."""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from encbench.cli import main  # noqa: E402

if __name__ == "__main__":
    sys.exit(main())
