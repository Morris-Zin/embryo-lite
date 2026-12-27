ALTER TABLE arrivals
    ADD COLUMN between_shops BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT arrivals_check,
    ADD CONSTRAINT arrivals_check CHECK (NUM_NONNULLS(supplier_id, supplier_name, transfer_id) + between_shops::INT = 1
           AND (NOT between_shops OR (brought_by IS NOT NULL AND purchase_id IS NULL)));
