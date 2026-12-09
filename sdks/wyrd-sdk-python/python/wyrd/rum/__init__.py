"""Browser RUM: register applications, relay browser batches, and upload source maps.

The server validates every batch against the application's Service, release,
and environment, and stores each event once. Collected events are explored
over HTTP in the Wyrd UI, which resolves error stacks against these private
source maps only for callers who may read source::

    rum = Rum()
    rum.put_application("storefront", {"service": "shop", "environments": ["production"]})
    receipt = rum.ingest("storefront", batch)
    rum.upload_source("storefront", {"release": "1.4.0", "minified_path": "/assets/app.js"}, data)
"""

from .._wyrd.rum import Rum

__all__ = ["Rum"]
