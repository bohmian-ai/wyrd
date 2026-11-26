"""Tenant usage: the logical bytes this tenant sent Wyrd, counted once when accepted.

The server sums the recorded hourly deltas and reports how current they are;
this handle only calls it::

    usage = Usage()
    report = usage.read({"from": "2026-11-01T00:00:00Z", "to": "2026-12-01T00:00:00Z"})
    report["total_bytes"]
"""

from .._wyrd.usage import Usage

__all__ = ["Usage"]
