-- Broken goods, money owed to suppliers, payments for other shops and product photos.
ALTER TABLE users ADD COLUMN can_check_broken INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_pay_suppliers INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_fix_recent_vouchers INTEGER NOT NULL DEFAULT 0;

ALTER TABLE shops ADD COLUMN takes_all_payments INTEGER NOT NULL DEFAULT 0 CHECK (takes_all_payments IN (0, 1));
ALTER TABLE shops ADD COLUMN uses_customer_prices INTEGER NOT NULL DEFAULT 0 CHECK (uses_customer_prices IN (0, 1));
ALTER TABLE customers ADD COLUMN price_level INTEGER CHECK (price_level BETWEEN 1 AND 5);
ALTER TABLE products ADD COLUMN photo_url TEXT;

ALTER TABLE sale_return_lines ADD COLUMN broken INTEGER NOT NULL DEFAULT 0 CHECK (broken IN (0, 1));
ALTER TABLE sale_return_lines ADD COLUMN broken_left INTEGER NOT NULL DEFAULT 0 CHECK (broken_left >= 0);
CREATE INDEX sale_return_lines_broken ON sale_return_lines(id) WHERE broken_left > 0;

CREATE TABLE broken_checks (
    id INTEGER PRIMARY KEY,
    return_line_id INTEGER NOT NULL REFERENCES sale_return_lines(id),
    outcome TEXT NOT NULL CHECK (outcome IN ('damaged', 'good', 'missing')),
    qty INTEGER NOT NULL CHECK (qty > 0),
    note TEXT NOT NULL DEFAULT '',
    -- Whose stock got goods that were not broken after all.
    to_shop_id INTEGER REFERENCES shops(id),
    move_id INTEGER UNIQUE REFERENCES stock_moves(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    CHECK ((outcome = 'good') = (to_shop_id IS NOT NULL) AND (outcome = 'good') = (move_id IS NOT NULL))
) STRICT;
CREATE INDEX broken_checks_line ON broken_checks(return_line_id);
CREATE INDEX broken_checks_date ON broken_checks(business_date);

ALTER TABLE purchases ADD COLUMN paid_cents INTEGER NOT NULL DEFAULT 0 CHECK (paid_cents BETWEEN 0 AND goods_cents);
CREATE INDEX purchases_unpaid ON purchases(supplier_id, shop_id) WHERE voided = 0 AND paid_cents < goods_cents;

CREATE TABLE supplier_payments (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    purchase_id INTEGER NOT NULL REFERENCES purchases(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    amount_cents INTEGER NOT NULL CHECK (amount_cents > 0),
    voided INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX supplier_payments_purchase ON supplier_payments(purchase_id);
CREATE INDEX supplier_payments_shop_date ON supplier_payments(shop_id, business_date);
-- Nobody wrote down what was owed before, so earlier purchases count as paid.
INSERT INTO supplier_payments (number, shop_id, purchase_id, user_id, business_date, amount_cents)
    SELECT s.code || '-SP-' || printf('%06d', ROW_NUMBER() OVER (PARTITION BY p.shop_id ORDER BY p.id)),
           p.shop_id, p.id, p.user_id, p.business_date, p.goods_cents
    FROM purchases p JOIN shops s ON s.id = p.shop_id WHERE p.voided = 0 AND p.goods_cents > 0;
INSERT INTO counters (shop_id, kind, last)
    SELECT shop_id, 'SP', COUNT(*) FROM supplier_payments GROUP BY shop_id;
UPDATE purchases SET paid_cents = goods_cents WHERE voided = 0;

CREATE TABLE new_voids (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('purchase', 'expense', 'receipt', 'supplier_payment')),
    ref_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id),
    reason TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (kind, ref_id)
) STRICT;
INSERT INTO new_voids SELECT id, kind, ref_id, user_id, reason, created_at FROM voids;
DROP TABLE voids;
ALTER TABLE new_voids RENAME TO voids;
