-- Gateway price catalog change propagation.
--
-- Servers hold the latest stored price catalog revision in memory. A stored
-- revision, or a refreshed fetch time of one, notifies wyrd_gateway_catalog
-- with the revision once the write commits, so every replica adopts the
-- latest stored revision without waiting for its own refresh. The payload is
-- the revision only, never the document.

CREATE FUNCTION platform.notify_gateway_catalog() RETURNS trigger
LANGUAGE plpgsql
SET search_path = ''
AS $$
BEGIN
    IF TG_OP = 'INSERT' OR NEW.fetched_at IS DISTINCT FROM OLD.fetched_at THEN
        PERFORM pg_catalog.pg_notify('wyrd_gateway_catalog', NEW.revision);
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER gateway_price_catalogs_notify_gateway_catalog
    AFTER INSERT OR UPDATE ON platform.gateway_price_catalogs
    FOR EACH ROW EXECUTE FUNCTION platform.notify_gateway_catalog();
