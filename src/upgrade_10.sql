-- The sending shop can correct a transfer, which is kept beside the counts.
CREATE TABLE new_transfer_events (
    id INTEGER PRIMARY KEY,
    transfer_id INTEGER NOT NULL REFERENCES transfers(id),
    product_id INTEGER NOT NULL REFERENCES products(id),
    kind TEXT NOT NULL CHECK (kind IN ('counted', 'back_to_sender', 'lost_by_sender',
                                       'lost_by_receiver', 'also_sent', 'found', 'miscounted',
                                       'corrected')),
    qty INTEGER NOT NULL CHECK (qty >= 0),
    note TEXT NOT NULL DEFAULT '',
    user_id INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
) STRICT;
INSERT INTO new_transfer_events SELECT id, transfer_id, product_id, kind, qty, note, user_id, created_at FROM transfer_events;
DROP TABLE transfer_events;
ALTER TABLE new_transfer_events RENAME TO transfer_events;
CREATE INDEX transfer_events_transfer ON transfer_events(transfer_id);
-- Extra goods that the sender did send now count as sent.
UPDATE transfer_lines SET qty = qty + (SELECT COALESCE(SUM(e.qty), 0) FROM transfer_events e
    WHERE e.transfer_id = transfer_lines.transfer_id AND e.product_id = transfer_lines.product_id
      AND e.kind = 'also_sent');
-- Goods that went straight from the sender to the receiver before version 10, past those
-- still on the way.
CREATE TABLE direct_moves (
    move_id INTEGER PRIMARY KEY REFERENCES stock_moves(id)
) STRICT;
INSERT INTO direct_moves
    SELECT o.id FROM transfer_events e JOIN stock_moves o
        ON o.kind = 'transfer' AND o.ref_id = e.transfer_id AND o.product_id = e.product_id AND o.qty = -e.qty
    JOIN stock_moves i ON i.id = (SELECT MIN(id) FROM stock_moves WHERE product_id = o.product_id AND id > o.id)
    WHERE e.kind = 'also_sent' AND i.kind = 'transfer' AND i.ref_id = o.ref_id AND i.qty = e.qty
    GROUP BY o.id;
