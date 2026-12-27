-- What the program before called the people, days, arrivals and owed goods that came from it.
CREATE TABLE carried (
    kind TEXT NOT NULL,
    outside_id TEXT NOT NULL,
    id BIGINT NOT NULL,
    PRIMARY KEY (kind, outside_id),
    UNIQUE (kind, id)
);
