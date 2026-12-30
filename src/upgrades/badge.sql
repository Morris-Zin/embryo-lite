
-- Only the owner can let a worker's current card open a staff account.
ALTER TABLE users ADD badge_person_id BIGINT UNIQUE REFERENCES people(id)
    CHECK (badge_person_id IS NULL OR (active AND role = 'staff' AND NOT phone));
ALTER TABLE sessions ADD by_badge BOOLEAN NOT NULL DEFAULT false;

-- A manager can replace attendance cards but cannot grant access to the till.
CREATE FUNCTION forget_badge() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN
    UPDATE users SET badge_person_id = NULL WHERE badge_person_id = OLD.id;
    RETURN NEW;
END $$;
CREATE TRIGGER forget_badge AFTER UPDATE ON people
    FOR EACH ROW WHEN (OLD.badge_hash IS DISTINCT FROM NEW.badge_hash OR NOT NEW.active)
    EXECUTE FUNCTION forget_badge();

CREATE FUNCTION end_badge_sessions() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN
    DELETE FROM sessions WHERE user_id = OLD.id AND by_badge;
    RETURN NEW;
END $$;
CREATE TRIGGER end_badge_sessions AFTER UPDATE ON users
    FOR EACH ROW WHEN (OLD.badge_person_id IS DISTINCT FROM NEW.badge_person_id)
    EXECUTE FUNCTION end_badge_sessions();
