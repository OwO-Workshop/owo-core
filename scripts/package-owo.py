#!/usr/bin/env python3
"""Unified OwO packaging, inside-out codesigning, and Zone-B1 verification CLI."""

from __future__ import annotations

import sys
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from owo_packaging.cli import main

if __name__ == "__main__":
    sys.exit(main())
