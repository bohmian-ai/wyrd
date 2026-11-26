"""Saved queries, charts and dashboards: tenant-owned, revisioned, shared explicitly.

The server versions, authorizes, audits and executes every request as the
caller; this handle only calls it::

    analytics = Analytics()
    saved = analytics.create({"title": "requests", "definition": query})
    analytics.update(saved["summary"]["id"], {"base_revision": 1, "title": "v2", "definition": query})
    run = analytics.execute({"target": {"asset": {"id": saved["summary"]["id"], "revision": 2}}})

Each execution runs with the caller's own data authority; a refusal or
failure is the run's ``outcome``, not an exception.
"""

from .._wyrd.analytics import Analytics

__all__ = ["Analytics"]
