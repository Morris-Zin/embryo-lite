-- Version 9 as it was. One extra item of a transfer was settled as also sent, while the ten
-- on the voucher were still on the way.
PRAGMA foreign_keys = 0;
PRAGMA user_version = 9;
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
CREATE TABLE counters (
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    kind TEXT NOT NULL,
    last INTEGER NOT NULL,
    PRIMARY KEY (shop_id, kind)
) STRICT, WITHOUT ROWID;
INSERT INTO "counters" VALUES(1,'T',1);
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    phone TEXT NOT NULL,
    address TEXT NOT NULL DEFAULT '',
    search_text TEXT NOT NULL,
    price_level INTEGER CHECK (price_level BETWEEN 1 AND 5)
) STRICT;
CREATE TABLE day_totals (
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    business_date TEXT NOT NULL,
    vouchers INTEGER NOT NULL DEFAULT 0,
    sales_cents INTEGER NOT NULL DEFAULT 0,
    -- Still owed on that day's sales.
    due_cents INTEGER NOT NULL DEFAULT 0,
    returns_cents INTEGER NOT NULL DEFAULT 0,
    refunds_cents INTEGER NOT NULL DEFAULT 0,
    receipts_cents INTEGER NOT NULL DEFAULT 0,
    expenses_cents INTEGER NOT NULL DEFAULT 0,
    -- Stock value that left with sales, minus what came back with returns.
    goods_cost_cents INTEGER NOT NULL DEFAULT 0,
    counts_cents INTEGER NOT NULL DEFAULT 0,
    corrections_cents INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (shop_id, business_date)
) STRICT, WITHOUT ROWID;
CREATE TABLE expenses (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    category TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    amount_cents INTEGER NOT NULL CHECK (amount_cents > 0),
    voided INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE known_costs (
    product_id INTEGER PRIMARY KEY REFERENCES products(id),
    qty INTEGER NOT NULL CHECK (qty > 0),
    value_cents INTEGER NOT NULL CHECK (value_cents >= 0),
    -- 0 when they were free or worth nothing, and nothing better is known.
    certain INTEGER NOT NULL CHECK (certain IN (0, 1))
) STRICT;
INSERT INTO "known_costs" VALUES(1,1,20000,1);
CREATE TABLE parked (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('sale', 'purchase')),
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL,
    body TEXT NOT NULL
) STRICT;
CREATE TABLE price_changes (
    id INTEGER PRIMARY KEY,
    product_id INTEGER NOT NULL REFERENCES products(id),
    level INTEGER NOT NULL,
    old_cents INTEGER,
    -- Empty when the price was removed.
    new_cents INTEGER,
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
) STRICT;
INSERT INTO "price_changes" VALUES(1,1,1,NULL,50000,1,1798090307);
INSERT INTO "price_changes" VALUES(2,1,2,NULL,40000,1,1798090307);
CREATE TABLE prices (
    product_id INTEGER NOT NULL REFERENCES products(id),
    level INTEGER NOT NULL CHECK (level BETWEEN 1 AND 5),
    price_cents INTEGER NOT NULL CHECK (price_cents > 0),
    PRIMARY KEY (product_id, level)
) STRICT, WITHOUT ROWID;
INSERT INTO "prices" VALUES(1,1,50000);
INSERT INTO "prices" VALUES(1,2,40000);
CREATE TABLE products (
    id INTEGER PRIMARY KEY,
    code TEXT NOT NULL UNIQUE COLLATE NOCASE,
    barcode TEXT UNIQUE COLLATE NOCASE,
    name TEXT NOT NULL,
    brand TEXT,
    product_group TEXT,
    subgroup TEXT,
    sale_unit TEXT NOT NULL,
    purchase_unit TEXT NOT NULL,
    units_per_purchase_unit INTEGER NOT NULL DEFAULT 1 CHECK (units_per_purchase_unit > 0),
    active INTEGER NOT NULL DEFAULT 1,
    -- Name, code and brand in one spelling, without spaces.
    search_text TEXT NOT NULL,
    -- For a packing code: the piece code that holds its stock and prices, and how many
    -- pieces are in it.
    base_product_id INTEGER REFERENCES products(id),
    base_units INTEGER NOT NULL DEFAULT 1 CHECK (base_units BETWEEN 1 AND 10000),
    -- The newest stock movement when this code was last linked. Purchases before it cannot be
    -- voided any more, because their goods became pieces.
    linked_after_move INTEGER NOT NULL DEFAULT 0,
    -- Grows with every change to a product. The newest one tells whether the names held in
    -- memory are still right.
    revision INTEGER NOT NULL DEFAULT 0,
    photo_url TEXT
) STRICT;
INSERT INTO "products" VALUES(1,'PEN',NULL,'Product PEN',NULL,NULL,NULL,'pcs','pcs',1,1,'productpen
pen
',NULL,1,0,1,NULL);
CREATE TABLE purchase_lines (
    id INTEGER PRIMARY KEY,
    purchase_id INTEGER NOT NULL REFERENCES purchases(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    purchase_qty INTEGER NOT NULL CHECK (purchase_qty > 0),
    stock_qty INTEGER NOT NULL CHECK (stock_qty > 0),
    unit_price_cents INTEGER NOT NULL,
    amount_cents INTEGER NOT NULL,
    freight_cents INTEGER NOT NULL,
    -- As on sale lines.
    discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (discount_cents >= 0),
    voucher_discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (voucher_discount_cents >= 0),
    foc INTEGER NOT NULL DEFAULT 0 CHECK (foc IN (0, 1)),
    stock_product_id INTEGER REFERENCES products(id),
    units INTEGER NOT NULL DEFAULT 1 CHECK (units > 0)
) STRICT;
CREATE TABLE purchases (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    supplier_id INTEGER NOT NULL REFERENCES suppliers(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    goods_cents INTEGER NOT NULL,
    freight_cents INTEGER NOT NULL,
    voided INTEGER NOT NULL DEFAULT 0,
    -- Discount on the whole voucher, already taken off goods_cents.
    discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (discount_cents >= 0),
    remark TEXT,
    -- Paid to the supplier. The rest of goods_cents is still owed.
    paid_cents INTEGER NOT NULL DEFAULT 0 CHECK (paid_cents BETWEEN 0 AND goods_cents)
) STRICT;
CREATE TABLE receipts (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    sale_id INTEGER NOT NULL REFERENCES sales(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    amount_cents INTEGER NOT NULL CHECK (amount_cents > 0),
    voided INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE requests (
    key TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    response TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE sale_lines (
    id INTEGER PRIMARY KEY,
    sale_id INTEGER NOT NULL REFERENCES sales(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    qty INTEGER NOT NULL CHECK (qty > 0),
    list_price_cents INTEGER,
    unit_price_cents INTEGER NOT NULL,
    amount_cents INTEGER NOT NULL,
    cost_cents INTEGER NOT NULL,
    -- Set when a voided purchase changed what these goods really cost.
    right_cost_cents INTEGER,
    returned_qty INTEGER NOT NULL DEFAULT 0,
    -- Empty when the price was typed and is not the price of the chosen number.
    price_level INTEGER CHECK (price_level BETWEEN 1 AND 5),
    -- The line's own discount, and its share of the voucher's. Both are off amount_cents.
    discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (discount_cents >= 0),
    voucher_discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (voucher_discount_cents >= 0),
    -- Free of charge. The price is kept for the voucher, and the amount is 0.
    foc INTEGER NOT NULL DEFAULT 0 CHECK (foc IN (0, 1)),
    -- For a packing code: the piece code whose stock moved, and how many pieces each had.
    stock_product_id INTEGER REFERENCES products(id),
    units INTEGER NOT NULL DEFAULT 1 CHECK (units > 0),
    CHECK (returned_qty BETWEEN 0 AND qty)
) STRICT;
CREATE TABLE sale_return_lines (
    id INTEGER PRIMARY KEY,
    return_id INTEGER NOT NULL REFERENCES sale_returns(id),
    sale_line_id INTEGER REFERENCES sale_lines(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    qty INTEGER NOT NULL CHECK (qty > 0),
    amount_cents INTEGER NOT NULL,
    cost_cents INTEGER NOT NULL,
    -- As on sale lines.
    stock_product_id INTEGER REFERENCES products(id),
    units INTEGER NOT NULL DEFAULT 1 CHECK (units > 0),
    -- Broken goods never go back into stock. The rest wait to be checked.
    broken INTEGER NOT NULL DEFAULT 0 CHECK (broken IN (0, 1)),
    broken_left INTEGER NOT NULL DEFAULT 0 CHECK (broken_left >= 0)
) STRICT;
CREATE TABLE sale_returns (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    sale_id INTEGER REFERENCES sales(id),
    customer_id INTEGER REFERENCES customers(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    total_cents INTEGER NOT NULL,
    cost_cents INTEGER NOT NULL,
    refund_cents INTEGER NOT NULL
) STRICT;
CREATE TABLE sales (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    customer_id INTEGER REFERENCES customers(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    total_cents INTEGER NOT NULL,
    returned_cents INTEGER NOT NULL DEFAULT 0,
    -- Money received minus money refunded for this voucher.
    paid_cents INTEGER NOT NULL DEFAULT 0,
    -- Discount on the whole voucher, already taken off the total.
    discount_cents INTEGER NOT NULL DEFAULT 0 CHECK (discount_cents >= 0),
    remark TEXT,
    CHECK (paid_cents BETWEEN 0 AND total_cents - returned_cents)
) STRICT;
CREATE TABLE sessions (
    token_hash TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    shop_id INTEGER REFERENCES shops(id),
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TABLE shops (
    id INTEGER PRIMARY KEY,
    code TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    -- Business days of sales history staff can see. 1 means today only.
    history_days INTEGER NOT NULL DEFAULT 1 CHECK (history_days BETWEEN 1 AND 366),
    default_price_level INTEGER NOT NULL DEFAULT 1 CHECK (default_price_level BETWEEN 1 AND 5),
    -- 1 asks for the quantity after a scan. 0 adds one to the voucher at once.
    scan_asks_qty INTEGER NOT NULL DEFAULT 1 CHECK (scan_asks_qty IN (0, 1)),
    -- 1 lets a sale take stock below zero. 0 refuses it, so that staff look at the shelf.
    sell_without_stock INTEGER NOT NULL DEFAULT 1 CHECK (sell_without_stock IN (0, 1)),
    -- 1 lets customers pay here for what they owe any shop.
    takes_all_payments INTEGER NOT NULL DEFAULT 0 CHECK (takes_all_payments IN (0, 1)),
    -- 1 starts a sale at the customer's own price level, if they have one.
    uses_customer_prices INTEGER NOT NULL DEFAULT 0 CHECK (uses_customer_prices IN (0, 1))
) STRICT;
INSERT INTO "shops" VALUES(1,'A','Shop A',1,1,1,1,0,0);
INSERT INTO "shops" VALUES(2,'B','Shop B',62,2,1,1,0,0);
CREATE TABLE stock (
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    qty INTEGER NOT NULL,
    value_cents INTEGER NOT NULL,
    PRIMARY KEY (shop_id, product_id),
    CHECK (CASE WHEN qty > 0 THEN value_cents >= 0 WHEN qty = 0 THEN value_cents = 0 ELSE value_cents <= 0 END)
) STRICT, WITHOUT ROWID;
INSERT INTO "stock" VALUES(1,1,19,380000);
INSERT INTO "stock" VALUES(2,1,1,20000);
CREATE TABLE stock_moves (
    id INTEGER PRIMARY KEY,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    business_date TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('sale', 'return', 'purchase', 'opening', 'count', 'void', 'transfer',
                                     'correction', 'transfer_correction')),
    ref_id INTEGER,
    qty INTEGER NOT NULL,
    value_cents INTEGER NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id)
) STRICT;
INSERT INTO "stock_moves" VALUES(1,1,1,'2026-12-24','opening',NULL,20,200000,1);
INSERT INTO "stock_moves" VALUES(2,1,1,'2026-12-24','transfer',1,-10,-100000,2);
INSERT INTO "stock_moves" VALUES(3,1,1,'2026-12-24','opening',NULL,10,300000,1);
INSERT INTO "stock_moves" VALUES(4,1,1,'2026-12-24','transfer',1,-1,-20000,1);
INSERT INTO "stock_moves" VALUES(5,2,1,'2026-12-24','transfer',1,1,20000,1);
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
CREATE TABLE suppliers (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    phone TEXT NOT NULL,
    address TEXT NOT NULL DEFAULT '',
    search_text TEXT NOT NULL
) STRICT;
CREATE TABLE transfer_events (
    id INTEGER PRIMARY KEY,
    transfer_id INTEGER NOT NULL REFERENCES transfers(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    kind TEXT NOT NULL CHECK (kind IN ('counted', 'back_to_sender', 'lost_by_sender',
                                       'lost_by_receiver', 'also_sent', 'found', 'miscounted')),
    qty INTEGER NOT NULL CHECK (qty >= 0),
    note TEXT NOT NULL DEFAULT '',
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
) STRICT;
INSERT INTO "transfer_events" VALUES(1,1,1,'counted',12,'',3,1798090307);
INSERT INTO "transfer_events" VALUES(2,1,1,'also_sent',1,'x',1,1798090307);
CREATE TABLE transfer_lines (
    id INTEGER PRIMARY KEY,
    transfer_id INTEGER NOT NULL REFERENCES transfers(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    -- What the other shop asked for, if anyone wrote it down.
    requested_qty INTEGER,
    -- What the sender says left the shop. 0 for goods only the receiver reported.
    qty INTEGER NOT NULL CHECK (qty >= 0),
    -- Still on the way, or missing once counted.
    left_qty INTEGER NOT NULL CHECK (left_qty >= 0),
    left_cents INTEGER NOT NULL CHECK (left_cents >= 0),
    -- The receiver's latest count. Empty means nobody counted, which is not the same as 0.
    counted_qty INTEGER CHECK (counted_qty >= 0),
    -- Put into the receiver's stock.
    received_qty INTEGER NOT NULL DEFAULT 0 CHECK (received_qty >= 0),
    -- Counted goods the owner decided did not come from this transfer.
    ignored_qty INTEGER NOT NULL DEFAULT 0 CHECK (ignored_qty >= 0),
    UNIQUE (transfer_id, product_id),
    CHECK (left_qty > 0 OR left_cents = 0)
) STRICT;
INSERT INTO "transfer_lines" VALUES(1,1,1,NULL,10,10,100000,12,1,0);
CREATE TABLE transfers (
    id INTEGER PRIMARY KEY,
    number TEXT NOT NULL UNIQUE,
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    to_shop_id INTEGER NOT NULL REFERENCES shops(id),
    user_id INTEGER NOT NULL REFERENCES users(id),
    business_date TEXT NOT NULL,
    -- When it was last counted or settled.
    last_date TEXT NOT NULL,
    CHECK (shop_id <> to_shop_id)
) STRICT;
INSERT INTO "transfers" VALUES(1,'A-T-000001',1,2,2,'2026-12-24','2026-12-24');
CREATE TABLE user_shops (
    user_id INTEGER NOT NULL REFERENCES users(id),
    shop_id INTEGER NOT NULL REFERENCES shops(id),
    PRIMARY KEY (user_id, shop_id)
) STRICT, WITHOUT ROWID;
INSERT INTO "user_shops" VALUES(2,1);
INSERT INTO "user_shops" VALUES(3,2);
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    username TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('owner', 'staff')),
    -- Change the stored price list.
    can_change_prices INTEGER NOT NULL DEFAULT 0,
    -- Sell or take back goods at a price that is not on the list.
    can_type_prices INTEGER NOT NULL DEFAULT 0,
    -- Take back goods without a voucher, or from a sale outside the shop's history.
    can_take_old_returns INTEGER NOT NULL DEFAULT 0,
    active INTEGER NOT NULL DEFAULT 1,
    -- Give a discount or goods free of charge when selling.
    can_discount INTEGER NOT NULL DEFAULT 1,
    -- The rest are explained in rights.rs.
    can_sell INTEGER NOT NULL DEFAULT 1,
    can_purchase INTEGER NOT NULL DEFAULT 1,
    can_correct_purchases INTEGER NOT NULL DEFAULT 1,
    can_take_returns INTEGER NOT NULL DEFAULT 1,
    can_transfer INTEGER NOT NULL DEFAULT 1,
    can_enter_expenses INTEGER NOT NULL DEFAULT 1,
    can_collect_debts INTEGER NOT NULL DEFAULT 1,
    can_add_customers INTEGER NOT NULL DEFAULT 1,
    can_see_all_vouchers INTEGER NOT NULL DEFAULT 0,
    can_see_costs INTEGER NOT NULL DEFAULT 0,
    can_see_other_shops_stock INTEGER NOT NULL DEFAULT 0,
    can_see_totals INTEGER NOT NULL DEFAULT 0,
    can_see_profit INTEGER NOT NULL DEFAULT 0,
    can_check_broken INTEGER NOT NULL DEFAULT 0,
    can_pay_suppliers INTEGER NOT NULL DEFAULT 0,
    can_fix_recent_vouchers INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO "users" VALUES(1,'owner','x','owner',0,0,0,1,1,1,1,1,1,1,1,1,1,0,0,0,0,0,0,0,0);
INSERT INTO "users" VALUES(2,'a','x','staff',0,0,0,1,1,1,1,1,1,1,1,1,1,0,0,1,0,0,0,0,0);
INSERT INTO "users" VALUES(3,'b','x','staff',0,0,0,1,1,1,1,1,1,1,1,1,1,0,0,1,0,0,0,0,0);
CREATE TABLE voids (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('purchase', 'expense', 'receipt', 'supplier_payment')),
    ref_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id),
    reason TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (kind, ref_id)
) STRICT;
CREATE INDEX customers_phone ON customers(phone);
CREATE INDEX suppliers_phone ON suppliers(phone);
CREATE INDEX products_base ON products(base_product_id) WHERE base_product_id IS NOT NULL;
CREATE INDEX products_revision ON products(revision);
CREATE INDEX price_changes_product ON price_changes(product_id, id);
CREATE INDEX stock_product ON stock(product_id);
CREATE INDEX stock_below_zero ON stock(shop_id) WHERE qty < 0;
CREATE INDEX stock_moves_product ON stock_moves(product_id, id);
CREATE INDEX stock_moves_ref ON stock_moves(kind, ref_id);
CREATE INDEX stock_moves_count ON stock_moves(shop_id, business_date) WHERE kind = 'count';
CREATE INDEX stock_moves_correction ON stock_moves(shop_id, business_date) WHERE kind = 'correction';
CREATE INDEX stock_moves_void ON stock_moves(product_id, id) WHERE kind = 'void';
CREATE INDEX sales_shop_date ON sales(shop_id, business_date);
CREATE INDEX sales_unpaid ON sales(customer_id, shop_id, business_date, total_cents, returned_cents, paid_cents)
    WHERE paid_cents < total_cents - returned_cents;
CREATE INDEX sale_lines_sale ON sale_lines(sale_id);
CREATE INDEX sale_returns_sale ON sale_returns(sale_id);
CREATE INDEX sale_returns_shop_date ON sale_returns(shop_id, business_date);
CREATE INDEX sale_return_lines_return ON sale_return_lines(return_id);
CREATE INDEX sale_return_lines_sale_line ON sale_return_lines(sale_line_id);
CREATE INDEX sale_return_lines_broken ON sale_return_lines(id) WHERE broken_left > 0;
CREATE INDEX broken_checks_line ON broken_checks(return_line_id);
CREATE INDEX broken_checks_date ON broken_checks(business_date);
CREATE INDEX receipts_sale ON receipts(sale_id);
CREATE INDEX receipts_shop_date ON receipts(shop_id, business_date);
CREATE INDEX purchases_shop_date ON purchases(shop_id, business_date);
CREATE INDEX purchases_unpaid ON purchases(supplier_id, shop_id) WHERE voided = 0 AND paid_cents < goods_cents;
CREATE INDEX purchase_lines_purchase ON purchase_lines(purchase_id);
CREATE INDEX supplier_payments_purchase ON supplier_payments(purchase_id);
CREATE INDEX supplier_payments_shop_date ON supplier_payments(shop_id, business_date);
CREATE INDEX transfers_from ON transfers(shop_id, business_date);
CREATE INDEX transfers_to ON transfers(to_shop_id, business_date);
CREATE INDEX transfers_last ON transfers(last_date);
CREATE INDEX transfer_lines_open ON transfer_lines(transfer_id)
    WHERE left_qty > 0 OR counted_qty > received_qty + ignored_qty;
CREATE INDEX transfer_lines_way ON transfer_lines(product_id) WHERE left_qty > 0;
CREATE INDEX transfer_events_transfer ON transfer_events(transfer_id);
CREATE INDEX expenses_shop_date ON expenses(shop_id, business_date);
CREATE INDEX parked_owner ON parked(user_id, shop_id, kind);
CREATE TRIGGER product_added AFTER INSERT ON products BEGIN
    UPDATE products SET revision = (SELECT MAX(revision) + 1 FROM products) WHERE id = NEW.id;
END;
CREATE TRIGGER product_changed AFTER UPDATE ON products WHEN NEW.revision = OLD.revision BEGIN
    UPDATE products SET revision = (SELECT MAX(revision) + 1 FROM products) WHERE id = NEW.id;
END;
CREATE TRIGGER sale_added AFTER INSERT ON sales BEGIN
    INSERT INTO day_totals (shop_id, business_date, vouchers, sales_cents, due_cents)
    VALUES (NEW.shop_id, NEW.business_date, 1, NEW.total_cents,
            NEW.total_cents - NEW.returned_cents - NEW.paid_cents)
    ON CONFLICT DO UPDATE SET vouchers = vouchers + excluded.vouchers,
        sales_cents = sales_cents + excluded.sales_cents,
        due_cents = due_cents + excluded.due_cents;
END;
CREATE TRIGGER sale_owes AFTER UPDATE OF total_cents, returned_cents, paid_cents ON sales BEGIN
    UPDATE day_totals SET
        sales_cents = sales_cents + NEW.total_cents - OLD.total_cents,
        due_cents = due_cents + (NEW.total_cents - NEW.returned_cents - NEW.paid_cents)
                              - (OLD.total_cents - OLD.returned_cents - OLD.paid_cents)
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
END;
CREATE TRIGGER return_added AFTER INSERT ON sale_returns BEGIN
    INSERT INTO day_totals (shop_id, business_date, returns_cents, refunds_cents)
    VALUES (NEW.shop_id, NEW.business_date, NEW.total_cents, NEW.refund_cents)
    ON CONFLICT DO UPDATE SET returns_cents = returns_cents + excluded.returns_cents,
        refunds_cents = refunds_cents + excluded.refunds_cents;
END;
CREATE TRIGGER receipt_added AFTER INSERT ON receipts BEGIN
    INSERT INTO day_totals (shop_id, business_date, receipts_cents)
    VALUES (NEW.shop_id, NEW.business_date, NEW.amount_cents)
    ON CONFLICT DO UPDATE SET receipts_cents = receipts_cents + excluded.receipts_cents;
END;
CREATE TRIGGER receipt_voided AFTER UPDATE OF voided ON receipts WHEN NEW.voided <> OLD.voided BEGIN
    UPDATE day_totals SET receipts_cents = receipts_cents + (OLD.voided - NEW.voided) * NEW.amount_cents
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
END;
CREATE TRIGGER expense_added AFTER INSERT ON expenses BEGIN
    INSERT INTO day_totals (shop_id, business_date, expenses_cents)
    VALUES (NEW.shop_id, NEW.business_date, NEW.amount_cents)
    ON CONFLICT DO UPDATE SET expenses_cents = expenses_cents + excluded.expenses_cents;
END;
CREATE TRIGGER expense_voided AFTER UPDATE OF voided ON expenses WHEN NEW.voided <> OLD.voided BEGIN
    UPDATE day_totals SET expenses_cents = expenses_cents + (OLD.voided - NEW.voided) * NEW.amount_cents
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
END;
CREATE TRIGGER stock_value_moved AFTER INSERT ON stock_moves
WHEN NEW.kind IN ('sale', 'return', 'count', 'correction') BEGIN
    INSERT INTO day_totals (shop_id, business_date, goods_cost_cents, counts_cents, corrections_cents)
    VALUES (NEW.shop_id, NEW.business_date,
            CASE WHEN NEW.kind IN ('sale', 'return') THEN -NEW.value_cents ELSE 0 END,
            CASE NEW.kind WHEN 'count' THEN NEW.value_cents ELSE 0 END,
            CASE NEW.kind WHEN 'correction' THEN NEW.value_cents ELSE 0 END)
    ON CONFLICT DO UPDATE SET goods_cost_cents = goods_cost_cents + excluded.goods_cost_cents,
        counts_cents = counts_cents + excluded.counts_cents,
        corrections_cents = corrections_cents + excluded.corrections_cents;
END;
