-- Which price number each line was sold at. Older sales did not record it.
ALTER TABLE sale_lines ADD COLUMN price_level INTEGER CHECK (price_level BETWEEN 1 AND 5);
