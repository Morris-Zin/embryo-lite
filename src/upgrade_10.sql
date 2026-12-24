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
