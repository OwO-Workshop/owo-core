"""Fail-closed Designated Requirement parsing for unified Dev <-> Prod signatures."""

from __future__ import annotations

import re

UNIFIED_DR_TOKENS = (
    "anchor apple generic",
    "subject.OU",
    "1.2.840.113635.100.6.2.6",
    "1.2.840.113635.100.6.1.13",
    "1.2.840.113635.100.6.2.1",
    "1.2.840.113635.100.6.1.2",
)


def extract_dr_ou_unique(dr: str) -> str:
    """Return the single consistent subject.OU, or empty if missing, spoofed, or conflicting.

    Quoted strings and /* comments */ are skipped so a spoofed OU inside those regions
    cannot satisfy verification.
    """
    n = len(dr)
    i = 0
    found = None
    while i < n:
        ch = dr[i]
        if ch == '"':
            i += 1
            closed = False
            while i < n:
                if dr[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if dr[i] == '"':
                    i += 1
                    closed = True
                    break
                i += 1
            if not closed:
                return ""
            continue
        if ch == "/" and i + 1 < n and dr[i + 1] == "*":
            end = dr.find("*/", i + 2)
            if end == -1:
                return ""
            i = end + 2
            continue
        if dr.startswith("subject.OU", i):
            prev_ok = i > 0 and dr[i - 1] == "["
            after = i + len("subject.OU")
            if not prev_ok or after >= n or dr[after] != "]":
                return ""
            j = after + 1
            while j < n and dr[j].isspace():
                j += 1
            if j >= n or dr[j] != "=":
                return ""
            j += 1
            while j < n and dr[j].isspace():
                j += 1
            if j >= n:
                return ""
            if dr[j] == '"':
                j += 1
                start = j
                end_q = dr.find('"', start)
                if end_q == -1:
                    return ""
                tok = dr[start:end_q]
                j = end_q + 1
            else:
                start = j
                while j < n and dr[j].isascii() and dr[j].isalnum():
                    j += 1
                tok = dr[start:j]
                if j < n and not (dr[j].isspace() or dr[j] == ")" or dr.startswith("/*", j)):
                    return ""
            if not tok or not (tok.isascii() and tok.isalnum()):
                return ""
            if found is None:
                found = tok
            elif found != tok:
                return ""
            i = j
            continue
        i += 1
    return found or ""


def dr_contains_identifier(dr_out: str, identifier: str) -> bool:
    """Accept quoted dotted identifiers and unquoted dotless identifiers such as owod."""
    if f'identifier "{identifier}"' in dr_out:
        return True
    return (
        re.search(
            rf"(^|\s)identifier\s+{re.escape(identifier)}(\s|$)",
            dr_out,
        )
        is not None
    )


def missing_unified_dr_token(dr_out: str, team_id: str) -> str:
    """Return the first missing unified-DR token, or empty if every token is present."""
    for req_tok in UNIFIED_DR_TOKENS + (team_id,):
        if req_tok not in dr_out:
            return req_tok
    return ""


def unified_dr_expression(identifier: str, team_id: str) -> str:
    """Build the Dev <-> Prod Designated Requirement expression for one identifier."""
    return (
        f'identifier "{identifier}" and anchor apple generic and '
        f'certificate leaf[subject.OU] = "{team_id}" and '
        f"((certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and "
        f"certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */) or "
        f"(certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */ and "
        f"certificate leaf[field.1.2.840.113635.100.6.1.2] /* exists */))"
    )
