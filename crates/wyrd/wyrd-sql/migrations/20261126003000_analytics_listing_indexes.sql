-- Saved analytics read paths walk an index in their own order instead of
-- sorting the tenant's assets.
--
-- A library or picker page lists one kind, most recently saved first, with
-- `(updated_at, id)` keyset paging; a Service family page or its latest
-- family dashboard lists one family's kind in the same order. The family
-- index supersedes the plain family index.
CREATE INDEX analytics_assets_listing
    ON wyrd.analytics_assets (data_tenant_id, kind, updated_at DESC, id DESC);

DROP INDEX wyrd.analytics_assets_by_service_family;
CREATE INDEX analytics_assets_family_listing
    ON wyrd.analytics_assets (data_tenant_id, service_family, kind, updated_at DESC, id DESC)
    WHERE service_family IS NOT NULL;
