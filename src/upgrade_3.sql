-- Transfers used to arrive at once. Now the receiving shop counts them, so finished
-- transfers become lines that were counted in full. Repeated products become one line.
CREATE TABLE new_transfers (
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
INSERT INTO new_transfers
    SELECT id, number, shop_id, to_shop_id, user_id, business_date, business_date FROM transfers;
DROP TABLE transfers;
ALTER TABLE new_transfers RENAME TO transfers;
CREATE INDEX transfers_from ON transfers(shop_id, business_date);
CREATE INDEX transfers_to ON transfers(to_shop_id, business_date);
CREATE INDEX transfers_last ON transfers(last_date);

CREATE TABLE new_lines (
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
INSERT INTO new_lines (transfer_id, product_id, qty, left_qty, left_cents,
                       counted_qty, received_qty)
    SELECT transfer_id, product_id, SUM(qty), 0, 0, SUM(qty), SUM(qty)
    FROM transfer_lines GROUP BY transfer_id, product_id ORDER BY MIN(id);
DROP TABLE transfer_lines;
ALTER TABLE new_lines RENAME TO transfer_lines;
-- Transfers that still need someone: goods not counted, missing, or more than were sent.
CREATE INDEX transfer_lines_open ON transfer_lines(transfer_id)
    WHERE left_qty > 0 OR counted_qty > received_qty + ignored_qty;
CREATE INDEX transfer_lines_way ON transfer_lines(product_id) WHERE left_qty > 0;

-- Every count and decision as it was made. Nothing here is ever changed.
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
CREATE INDEX transfer_events_transfer ON transfer_events(transfer_id);
INSERT INTO transfer_events (transfer_id, product_id, kind, qty, user_id, created_at)
    SELECT l.transfer_id, l.product_id, 'counted', l.qty, t.user_id, unixepoch(t.business_date)
    FROM transfer_lines l JOIN transfers t ON t.id = l.transfer_id ORDER BY l.id;
