-- Card list orders.
--
-- A family's version chooser and Versions table page one family's versions
-- highest SemVer precedence first. `version_precedence` is that precedence as
-- bytes whose byte order is SemVer precedence order:
--
--   major, minor, patch      eight unsigned big-endian bytes each
--   release tag              0x02 stable, 0x01 prerelease
--   each prerelease id       0x01, eight-byte digit count, the digits (numeric)
--                            0x02, the ASCII text, 0x00 (alphanumeric)
--   prerelease end           0x00
--
-- Numeric identifiers sort before alphanumeric ones and by value (SemVer has
-- no leading zeros, so digit count then digits is numeric order); text sorts
-- by ASCII; a shorter identifier list sorts first. Build metadata is not
-- precedence and is dropped, so builds of one release tie and the Card UID
-- breaks the tie. Stored versions are validated SemVer whose core fits the
-- existing BIGINT version columns.
CREATE FUNCTION wyrd.semver_precedence(version TEXT) RETURNS BYTEA
LANGUAGE sql
IMMUTABLE STRICT PARALLEL SAFE
SET search_path = ''
AS $$
    SELECT pg_catalog.int8send(pg_catalog.split_part(core, '.', 1)::bigint)
        || pg_catalog.int8send(pg_catalog.split_part(core, '.', 2)::bigint)
        || pg_catalog.int8send(pg_catalog.split_part(core, '.', 3)::bigint)
        || CASE WHEN pre IS NULL THEN pg_catalog.decode('02', 'hex')
           ELSE pg_catalog.decode('01', 'hex')
             || (SELECT pg_catalog.string_agg(
                          CASE WHEN id OPERATOR(pg_catalog.~) '^[0-9]+$'
                               THEN pg_catalog.decode('01', 'hex')
                                 || pg_catalog.int8send(pg_catalog.length(id)::bigint)
                                 || pg_catalog.textsend(id)
                               ELSE pg_catalog.decode('02', 'hex')
                                 || pg_catalog.textsend(id)
                                 || pg_catalog.decode('00', 'hex')
                          END, ''::bytea ORDER BY position)
                   FROM pg_catalog.unnest(pg_catalog.string_to_array(pre, '.'))
                        WITH ORDINALITY AS identifiers(id, position))
             || pg_catalog.decode('00', 'hex')
           END
      FROM (SELECT pg_catalog.split_part(release, '-', 1) AS core,
                   CASE WHEN pg_catalog.strpos(release, '-') > 0
                        THEN pg_catalog.substr(release, pg_catalog.strpos(release, '-') + 1)
                   END AS pre
              FROM (SELECT pg_catalog.split_part(version, '+', 1) AS release) AS stripped
           ) AS parts
$$;

ALTER TABLE wyrd.cards
    ADD COLUMN version_precedence BYTEA
    GENERATED ALWAYS AS (wyrd.semver_precedence(version)) STORED;

-- One family's versions, highest precedence first; the UID orders ties.
CREATE INDEX cards_family_version_page
    ON wyrd.cards (data_tenant_id, kind, name, version_precedence DESC, card_uid DESC)
    WHERE status <> 'deleted';

-- The inventory's registration-order pages, across kinds and for one kind.
CREATE INDEX cards_registration_page
    ON wyrd.cards (data_tenant_id, created_at, card_uid)
    WHERE status <> 'deleted';

CREATE INDEX cards_kind_registration_page
    ON wyrd.cards (data_tenant_id, kind, created_at, card_uid)
    WHERE status <> 'deleted';
