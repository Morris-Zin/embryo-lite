-- Phones that lie in a shop and stay signed in, see phones.rs. Each is an account of its own.
ALTER TABLE users ADD COLUMN phone BOOLEAN NOT NULL DEFAULT false;
CREATE TABLE phones (
    user_id BIGINT PRIMARY KEY REFERENCES users(id),
    shop_id BIGINT NOT NULL REFERENCES shops(id),
    added_by BIGINT NOT NULL REFERENCES users(id),
    added_at BIGINT NOT NULL,
    -- Waits for a phone to begin with it.
    code_hash TEXT UNIQUE,
    code_until BIGINT,
    key_hash TEXT UNIQUE,
    -- To the hour.
    seen_at BIGINT,
    CHECK ((code_hash IS NULL) = (code_until IS NULL)),
    CHECK (key_hash IS NULL OR seen_at IS NOT NULL)
);
