-- Card inserts on the verification target channel.
--
-- Servers cache workload root graphs and Card kinds, including the absence
-- of a Card a root's spec names. The update and delete triggers already
-- notify '<data_tenant_id>|<card_uid>' on wyrd_verification_target; an
-- inserted Card notifies the same payload, so a cached absence or a root
-- graph missing that Card is dropped once the insert commits.

CREATE FUNCTION wyrd.notify_verification_target_card_insert() RETURNS trigger
LANGUAGE plpgsql
SET search_path = ''
AS $$
BEGIN
    PERFORM pg_catalog.pg_notify(
        'wyrd_verification_target',
        NEW.data_tenant_id::text || '|' || NEW.card_uid::text);
    RETURN NULL;
END
$$;

CREATE TRIGGER cards_notify_verification_target_insert
    AFTER INSERT ON wyrd.cards
    FOR EACH ROW EXECUTE FUNCTION wyrd.notify_verification_target_card_insert();
