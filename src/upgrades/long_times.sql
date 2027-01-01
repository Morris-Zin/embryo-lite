-- The movements of a product in blocks of 500, added up once. A movement never changes, so a
-- block stays right for good. A question about years adds up blocks, and reads single movements
-- only from those that its first and last day cut through, and after the last block.
CREATE TABLE move_blocks (
    product_id BIGINT NOT NULL REFERENCES products(id),
    -- Every movement of the product from the first to the last is in it, whatever its shop.
    last_move BIGINT NOT NULL,
    first_move BIGINT NOT NULL,
    -- The earliest and the latest day among them. A sale made offline arrives late.
    from_date DATE NOT NULL,
    to_date DATE NOT NULL,
    shop_id BIGINT NOT NULL REFERENCES shops(id),
    kind TEXT NOT NULL,
    -- Those that moved goods. The others only correct a value.
    moves BIGINT NOT NULL,
    in_qty BIGINT NOT NULL,
    out_qty BIGINT NOT NULL,
    sold_cents BIGINT NOT NULL,
    PRIMARY KEY (product_id, last_move, shop_id, kind)
);
-- Makes at most this many blocks, oldest first, and says whether it made so many. Nobody may move the product meanwhile: whoever
-- calls this has locked it. So every later movement has a higher id than all that it sees.
CREATE FUNCTION add_up_moves(product BIGINT, most BIGINT) RETURNS BOOLEAN LANGUAGE sql AS $$
    WITH new AS (
        SELECT m.*, (ROW_NUMBER() OVER (ORDER BY id) - 1) / 500 AS block
        FROM (SELECT * FROM stock_moves WHERE product_id = product
              AND id > (SELECT COALESCE(MAX(last_move), 0) FROM move_blocks WHERE product_id = product)
              ORDER BY id LIMIT most * 500) m),
    blocks AS (
        SELECT block, MIN(id) AS first_move, MAX(id) AS last_move,
               MIN(business_date) AS from_date, MAX(business_date) AS to_date
        FROM new GROUP BY block HAVING COUNT(*) = 500),
    made AS (
        INSERT INTO move_blocks
        SELECT product, b.last_move, b.first_move, b.from_date, b.to_date, n.shop_id, n.kind,
               COUNT(*) FILTER (WHERE n.qty <> 0), COALESCE(SUM(n.qty) FILTER (WHERE n.qty > 0), 0),
               COALESCE(-SUM(n.qty) FILTER (WHERE n.qty < 0), 0), COALESCE(SUM(l.amount_cents), 0)
        FROM new n JOIN blocks b USING (block)
        LEFT JOIN sale_lines l ON n.kind = 'sale' AND l.id = n.line_id
        GROUP BY b.last_move, b.first_move, b.from_date, b.to_date, n.shop_id, n.kind)
    SELECT COUNT(*) = most FROM blocks
$$;

-- To look for words in the remarks without reading the sales that have none.
CREATE INDEX sales_remark ON sales(shop_id, business_date, id) WHERE remark IS NOT NULL;
-- What a customer paid for several sales at once.
CREATE INDEX receipts_customer ON receipts(customer_id, business_date, id)
    WHERE customer_id IS NOT NULL;

-- While nobody else uses the database, so nobody has to be locked out.
SELECT COUNT(add_up_moves(id, 1000000)) FROM products;
