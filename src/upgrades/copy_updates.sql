-- Only the latest writer of a place or a price list is needed. The row changes
-- in the voucher transaction itself. Nothing is consumed by a reader, so different
-- servers can read at different times. A NULL shop means prices, including a
-- packing code losing an override without changing the amount in cents.
CREATE TABLE copy_updates (
    product_id BIGINT NOT NULL,
    shop_id BIGINT,
    transaction_id XID8 NOT NULL,
    UNIQUE NULLS NOT DISTINCT (product_id, shop_id)
);
CREATE INDEX copy_updates_since ON copy_updates(transaction_id);

CREATE FUNCTION copy_changed() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    product BIGINT;
    shop BIGINT;
BEGIN
    IF TG_OP = 'DELETE' THEN
        product := OLD.product_id;
        IF TG_TABLE_NAME = 'stock' THEN shop := OLD.shop_id; END IF;
    ELSE
        product := NEW.product_id;
        IF TG_TABLE_NAME = 'stock' THEN shop := NEW.shop_id; END IF;
    END IF;
    INSERT INTO copy_updates VALUES (product, shop, pg_current_xact_id())
    ON CONFLICT (product_id, shop_id) DO UPDATE SET transaction_id = excluded.transaction_id
        WHERE copy_updates.transaction_id <> excluded.transaction_id;
    RETURN NULL;
END $$;
CREATE TRIGGER copy_quantity AFTER INSERT OR DELETE OR UPDATE OF qty ON stock
    FOR EACH ROW EXECUTE FUNCTION copy_changed();
CREATE TRIGGER copy_price AFTER INSERT OR DELETE OR UPDATE OF price_cents ON prices
    FOR EACH ROW EXECUTE FUNCTION copy_changed();
