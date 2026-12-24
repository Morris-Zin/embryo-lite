-- Reports and searches used to read every voucher and product each time. These keep what
-- they need ready.
ALTER TABLE products ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
UPDATE products SET revision = id;
CREATE INDEX products_revision ON products(revision);
CREATE TRIGGER product_added AFTER INSERT ON products BEGIN
    UPDATE products SET revision = (SELECT MAX(revision) + 1 FROM products) WHERE id = NEW.id;
END;
CREATE TRIGGER product_changed AFTER UPDATE ON products WHEN NEW.revision = OLD.revision BEGIN
    UPDATE products SET revision = (SELECT MAX(revision) + 1 FROM products) WHERE id = NEW.id;
END;

-- Holds all that the list of debts needs.
DROP INDEX sales_unpaid;
CREATE INDEX sales_unpaid ON sales(customer_id, shop_id, business_date, total_cents, returned_cents, paid_cents)
    WHERE paid_cents < total_cents - returned_cents;

-- Voids are few, but a busy product has many movements.
CREATE INDEX stock_moves_void ON stock_moves(product_id, id) WHERE kind = 'void';

-- What reports add up, for each shop and day. Only the triggers below write here, so no
-- voucher can forget to. `check` compares it with the vouchers.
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
INSERT INTO day_totals (shop_id, business_date, vouchers, sales_cents, due_cents, returns_cents,
                        refunds_cents, receipts_cents, expenses_cents, goods_cost_cents,
                        counts_cents, corrections_cents)
SELECT shop_id, business_date, SUM(vouchers), SUM(sales_cents), SUM(due_cents), SUM(returns_cents),
       SUM(refunds_cents), SUM(receipts_cents), SUM(expenses_cents), SUM(goods_cost_cents),
       SUM(counts_cents), SUM(corrections_cents)
FROM (
    SELECT shop_id, business_date, 1 AS vouchers, total_cents AS sales_cents,
           total_cents - returned_cents - paid_cents AS due_cents, 0 AS returns_cents,
           0 AS refunds_cents, 0 AS receipts_cents, 0 AS expenses_cents, 0 AS goods_cost_cents,
           0 AS counts_cents, 0 AS corrections_cents
    FROM sales
    UNION ALL
    SELECT shop_id, business_date, 0, 0, 0, total_cents, refund_cents, 0, 0, 0, 0, 0
    FROM sale_returns
    UNION ALL
    SELECT shop_id, business_date, 0, 0, 0, 0, 0, amount_cents * (1 - voided), 0, 0, 0, 0
    FROM receipts
    UNION ALL
    SELECT shop_id, business_date, 0, 0, 0, 0, 0, 0, amount_cents * (1 - voided), 0, 0, 0
    FROM expenses
    UNION ALL
    SELECT shop_id, business_date, 0, 0, 0, 0, 0, 0, 0,
           CASE WHEN kind IN ('sale', 'return') THEN -value_cents ELSE 0 END,
           CASE kind WHEN 'count' THEN value_cents ELSE 0 END,
           CASE kind WHEN 'correction' THEN value_cents ELSE 0 END
    FROM stock_moves
    WHERE kind IN ('sale', 'return', 'count', 'correction')
) GROUP BY shop_id, business_date;
