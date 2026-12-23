-- Whether scanning a product asks for the quantity or adds one at once.
ALTER TABLE shops ADD COLUMN scan_asks_qty INTEGER NOT NULL DEFAULT 1 CHECK (scan_asks_qty IN (0, 1));
