-- Storage is measured from bifrost.storage.objects, so no caller lists the
-- tenant's table pointers any longer. Drop the definer that
-- 20261126004000_bifrost_table_metadata_locations.sql added.
DROP FUNCTION vala.bifrost_table_metadata_locations();
