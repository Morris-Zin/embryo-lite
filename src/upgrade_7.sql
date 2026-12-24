-- Sales below zero stock, rights per account, remarks and parked vouchers.
CREATE TABLE new_stock (
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    qty INTEGER NOT NULL,
    value_cents INTEGER NOT NULL,
    PRIMARY KEY (shop_id, product_id),
    CHECK (CASE WHEN qty > 0 THEN value_cents >= 0 WHEN qty = 0 THEN value_cents = 0 ELSE value_cents <= 0 END)
) STRICT, WITHOUT ROWID;
INSERT INTO new_stock SELECT shop_id, product_id, qty, value_cents FROM stock;
DROP TABLE stock;
ALTER TABLE new_stock RENAME TO stock;
CREATE INDEX stock_product ON stock(product_id);
CREATE INDEX stock_below_zero ON stock(shop_id) WHERE qty < 0;

CREATE TABLE known_costs (
    product_id INTEGER PRIMARY KEY REFERENCES products(id),
    qty INTEGER NOT NULL CHECK (qty > 0),
    value_cents INTEGER NOT NULL CHECK (value_cents >= 0),
    certain INTEGER NOT NULL CHECK (certain IN (0, 1))
) STRICT;

ALTER TABLE shops ADD COLUMN sell_without_stock INTEGER NOT NULL DEFAULT 1 CHECK (sell_without_stock IN (0, 1));

ALTER TABLE users ADD COLUMN can_sell INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_purchase INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_correct_purchases INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_take_returns INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_transfer INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_enter_expenses INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_collect_debts INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_add_customers INTEGER NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN can_see_all_vouchers INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_see_costs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_see_other_shops_stock INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_see_totals INTEGER NOT NULL DEFAULT 0;
ALTER TABLE users ADD COLUMN can_see_profit INTEGER NOT NULL DEFAULT 0;

ALTER TABLE sales ADD COLUMN remark TEXT;
ALTER TABLE purchases ADD COLUMN remark TEXT;

CREATE TABLE parked (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('sale', 'purchase')),
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;
CREATE INDEX parked_owner ON parked(user_id, shop_id, kind);
