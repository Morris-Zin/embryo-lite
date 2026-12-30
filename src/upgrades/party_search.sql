-- A name or a phone that contains a word also contains its last three characters.
-- One index covers both. Extra matches, even across the join, are checked by STRPOS.
CREATE FUNCTION party_triples(t TEXT) RETURNS TEXT[] LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT ARRAY(SELECT SUBSTR(t, i, 3) FROM GENERATE_SERIES(1, LENGTH(t) - 2) i)
$$;
-- Lookups are much more frequent than edits. Avoid scanning a pending list after an import.
CREATE INDEX customers_triples ON customers USING GIN (party_triples(search_text || phone))
    WITH (fastupdate = off);
CREATE INDEX suppliers_triples ON suppliers USING GIN (party_triples(search_text || phone))
    WITH (fastupdate = off);
