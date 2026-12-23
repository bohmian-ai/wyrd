-- Gateway shared usage change propagation.
--
-- Each server admits against memory and a shared view of the other servers'
-- usage rows. A committed change of a usage row notifies wyrd_gateway_usage
-- with '<data_tenant_id>|<server_id>' of the row, so other servers reload
-- that tenant's view without waiting for their scheduled refresh. An UPDATE
-- that leaves the row unchanged notifies nothing. The payload names no usage
-- value; servers read the committed rows.

CREATE FUNCTION wyrd.notify_gateway_usage() RETURNS trigger
LANGUAGE plpgsql
SET search_path = ''
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM pg_catalog.pg_notify(
            'wyrd_gateway_usage', OLD.data_tenant_id::text || '|' || OLD.server_id::text);
    ELSIF TG_OP = 'INSERT' OR NEW IS DISTINCT FROM OLD THEN
        PERFORM pg_catalog.pg_notify(
            'wyrd_gateway_usage', NEW.data_tenant_id::text || '|' || NEW.server_id::text);
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER gateway_usage_windows_notify_usage
    AFTER INSERT OR UPDATE OR DELETE ON wyrd.gateway_usage_windows
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_gateway_usage();

CREATE TRIGGER gateway_usage_concurrency_notify_usage
    AFTER INSERT OR UPDATE OR DELETE ON wyrd.gateway_usage_concurrency
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_gateway_usage();

CREATE TRIGGER gateway_usage_spend_notify_usage
    AFTER INSERT OR UPDATE OR DELETE ON wyrd.gateway_usage_spend
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_gateway_usage();
