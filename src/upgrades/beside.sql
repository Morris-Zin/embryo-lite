-- Another program that stands by while the shops move to this one, see beside.rs. Without a row
-- in `sides`, nothing of this does anything.
CREATE TABLE sides (
    shop_id BIGINT NOT NULL REFERENCES shops(id),
    kind TEXT NOT NULL CHECK (kind IN ('arrivals', 'owed_goods', 'expenses', 'attendance', 'payments')),
    -- Where this kind of work of the shop is written down. `closing`: nowhere for a moment.
    side TEXT NOT NULL CHECK (side IN ('here', 'there', 'closing')),
    -- Counts the changes. The other program decides, and a higher one is newer.
    turn BIGINT NOT NULL CHECK (turn >= 0),
    -- Read since this server started, and nobody said since that it is old.
    sure BOOLEAN NOT NULL,
    -- This server was put back from a backup, and the other program has more of this work. It
    -- stays closed until the next change.
    lacks BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (shop_id, kind)
);
-- Another number whenever this server stops being sure. An answer of the other program that was
-- read before counts for nothing. By chance and not one more each time, because a server that was
-- put back from a backup would count to the same number again.
CREATE TABLE sides_asked (
    one BOOLEAN PRIMARY KEY DEFAULT true CHECK (one),
    number BIGINT NOT NULL DEFAULT 1,
    -- With a courier, nothing is written down after a start before it has said which sides there
    -- are, also if this server knows of none: it may have been put back from before the first.
    heard BOOLEAN NOT NULL DEFAULT true,
    -- The other program counts what it was brought, and says here how far it is. A lower number
    -- than it has heard from here before means that this server was put back from a backup.
    look BIGINT NOT NULL DEFAULT 0
);
INSERT INTO sides_asked DEFAULT VALUES;
-- An entry that was written down here first, and did not come from the other program.
ALTER TABLE carried ADD COLUMN made_here BOOLEAN NOT NULL DEFAULT false;

-- What changed here and has to be told to the other program: a row for each record, not for
-- each change, because it gets the record as it is then.
CREATE SEQUENCE outbox_seq;
CREATE TABLE outbox (
    kind TEXT NOT NULL,
    id BIGINT NOT NULL,
    shop_id BIGINT NOT NULL REFERENCES shops(id),
    seq BIGINT NOT NULL,
    -- Of the newest state that the other program has.
    told_seq BIGINT NOT NULL DEFAULT 0,
    changed_at BIGINT NOT NULL,
    -- Why the other program does not take it. The next change is told again.
    refused TEXT,
    PRIMARY KEY (kind, id)
);
CREATE INDEX outbox_waiting ON outbox(seq) WHERE told_seq < seq;
CREATE INDEX outbox_newest ON outbox(seq);

-- Called with the kind of work, what the record is called, and how to find it from the row that
-- changed. Refuses the change if this work belongs to the other side, or if nobody said yet where
-- it belongs. A change of only the column in the third argument is nothing to the other side.
CREATE FUNCTION goes_along() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE
    record_id BIGINT;
    shop BIGINT;
    found_side TEXT;
    is_sure BOOLEAN;
    of_person BIGINT;
BEGIN
    IF current_setting('embryo.carrying', true) = 'on'
        OR (NOT EXISTS (SELECT 1 FROM sides) AND (SELECT heard FROM sides_asked)) THEN
        RETURN NULL;
    END IF;
    IF TG_NARGS > 2 AND TG_OP = 'UPDATE' THEN
        IF to_jsonb(OLD) - TG_ARGV[2] - 'version' = to_jsonb(NEW) - TG_ARGV[2] - 'version' THEN
            RETURN NULL;
        END IF;
    END IF;
    IF TG_TABLE_NAME = 'attendance_events' THEN
        record_id := NEW.attendance_id;
        SELECT a.shop_id INTO shop FROM attendance a WHERE a.id = record_id;
    ELSIF TG_TABLE_NAME = 'photo_links' THEN
        record_id := NEW.of_id;
        shop := NEW.shop_id;
        IF TG_ARGV[1] = 'attendance' THEN
            SELECT a.id, a.shop_id INTO record_id, shop
            FROM attendance_events e JOIN attendance a ON a.id = e.attendance_id
            WHERE e.id = NEW.of_id;
        ELSIF TG_ARGV[1] = 'person' THEN
            SELECT p.shop_id INTO shop FROM people p WHERE p.id = NEW.of_id;
        END IF;
    ELSE
        record_id := NEW.id;
        shop := NEW.shop_id;
    END IF;
    -- Whoever changes the side waits for what is being saved, and what comes later sees it.
    SELECT s.side, s.sure INTO found_side, is_sure FROM sides s
    WHERE s.shop_id = shop AND s.kind = TG_ARGV[0] FOR SHARE;
    IF found_side IS DISTINCT FROM 'here' OR NOT is_sure THEN
        RAISE EXCEPTION 'the other side writes down %', TG_ARGV[0] USING ERRCODE = 'EL001';
    END IF;
    -- Someone who was added before there were sides is not known there yet.
    IF TG_TABLE_NAME IN ('attendance', 'late_scans') THEN
        of_person := (to_jsonb(NEW)->>'person_id')::BIGINT;
        INSERT INTO outbox (kind, id, shop_id, seq, changed_at)
        SELECT 'person', p.id, p.shop_id, nextval('outbox_seq'), EXTRACT(EPOCH FROM now())::BIGINT
        FROM people p WHERE p.id = of_person
            AND NOT EXISTS (SELECT 1 FROM carried c WHERE c.kind = 'person' AND c.id = p.id)
        ON CONFLICT DO NOTHING;
    END IF;
    INSERT INTO outbox AS o (kind, id, shop_id, seq, changed_at)
    VALUES (TG_ARGV[1], record_id, shop, nextval('outbox_seq'), EXTRACT(EPOCH FROM now())::BIGINT)
    ON CONFLICT (kind, id) DO UPDATE SET shop_id = excluded.shop_id,
        -- Drawn once the row is locked, or the number of two at once could go down.
        seq = nextval('outbox_seq'),
        changed_at = excluded.changed_at, refused = NULL;
    RETURN NULL;
END $$;

CREATE TRIGGER arrivals_go_along AFTER INSERT OR UPDATE ON arrivals
    FOR EACH ROW EXECUTE FUNCTION goes_along('arrivals', 'arrival', 'purchase_id');
CREATE TRIGGER owed_goods_go_along AFTER INSERT OR UPDATE ON owed_goods
    FOR EACH ROW EXECUTE FUNCTION goes_along('owed_goods', 'owed');
CREATE TRIGGER expenses_go_along AFTER INSERT OR UPDATE ON expenses
    FOR EACH ROW EXECUTE FUNCTION goes_along('expenses', 'expense');
-- One that waits for the owner goes over too. Once it is accepted, the expense takes its place.
CREATE TRIGGER late_expenses_go_along AFTER INSERT OR UPDATE ON late_entries
    FOR EACH ROW WHEN (NEW.expense_id IS NULL)
    EXECUTE FUNCTION goes_along('expenses', 'late_expense');
CREATE TRIGGER noted_payments_go_along AFTER INSERT OR UPDATE ON noted_payments
    FOR EACH ROW EXECUTE FUNCTION goes_along('payments', 'payment');
CREATE TRIGGER people_go_along AFTER INSERT OR UPDATE ON people
    FOR EACH ROW EXECUTE FUNCTION goes_along('attendance', 'person', 'badge_hash');
CREATE TRIGGER attendance_goes_along AFTER INSERT OR UPDATE ON attendance
    FOR EACH ROW EXECUTE FUNCTION goes_along('attendance', 'attendance');
CREATE TRIGGER attendance_events_go_along AFTER INSERT ON attendance_events
    FOR EACH ROW EXECUTE FUNCTION goes_along('attendance', 'attendance');
CREATE TRIGGER late_scans_go_along AFTER INSERT OR UPDATE ON late_scans
    FOR EACH ROW EXECUTE FUNCTION goes_along('attendance', 'late_scan');
CREATE TRIGGER arrival_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'arrival') EXECUTE FUNCTION goes_along('arrivals', 'arrival');
CREATE TRIGGER owed_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'owed') EXECUTE FUNCTION goes_along('owed_goods', 'owed');
CREATE TRIGGER expense_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'expense') EXECUTE FUNCTION goes_along('expenses', 'expense');
CREATE TRIGGER payment_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'noted_payment') EXECUTE FUNCTION goes_along('payments', 'payment');
CREATE TRIGGER person_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'person') EXECUTE FUNCTION goes_along('attendance', 'person');
CREATE TRIGGER attendance_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'attendance')
    EXECUTE FUNCTION goes_along('attendance', 'attendance');
CREATE TRIGGER late_scan_photos_go_along AFTER INSERT OR UPDATE ON photo_links
    FOR EACH ROW WHEN (NEW.kind = 'late_scan')
    EXECUTE FUNCTION goes_along('attendance', 'late_scan');
