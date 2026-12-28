"""Fail-closed packaging errors with the Charter 3-part Error / Cause / Fix shape."""

from __future__ import annotations

import sys


class PackagingError(Exception):
    """A packaging, signing, or verification failure that must stop the caller."""

    def __init__(self, error: str, cause: str, fix: str, exit_code: int = 1) -> None:
        super().__init__(error)
        self.error = error
        self.cause = cause
        self.fix = fix
        self.exit_code = exit_code

    def emit(self) -> None:
        """Write the 3-part message to stderr."""
        sys.stderr.write(f"Error: {self.error}\nCause: {self.cause}\nFix: {self.fix}\n")


def fail(error: str, cause: str, fix: str, exit_code: int = 1) -> None:
    """Raise a PackagingError with the Charter 3-part message."""
    raise PackagingError(error, cause, fix, exit_code)
