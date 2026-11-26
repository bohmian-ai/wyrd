"""Browser RUM: register applications, relay browser batches, upload source maps, and read results.

The server validates every batch against the application's Service, release,
and environment, stores each event once, and resolves error stacks against
private source maps only for callers who may read source::

    rum = Rum()
    rum.put_application("storefront", {"service": "shop", "environments": ["production"]})
    receipt = rum.ingest("storefront", batch)
    rum.upload_source("storefront", {"release": "1.4.0", "minified_path": "/assets/app.js"}, data)
    detail = rum.error("storefront", event_id, {"from": start, "to": end})
"""

from .._wyrd.rum import Rum

__all__ = ["Rum"]
