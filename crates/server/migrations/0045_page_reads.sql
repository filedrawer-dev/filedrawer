-- The page counter (design.md, Agent interface): how many different readers fetched
-- the home page and the install path's pages each UTC day, by any client, kept apart
-- as a browser's (`page`) or anything else's (`other`). The owner reads it through SQL.

-- A reader of a page on one UTC day, as a hash salted with a key that lives only in
-- the server's memory, until the hourly tidier closes the day. `path` is the page's
-- path, with no CHECK, so counting another page needs no migration.
CREATE TABLE page_readers (
    path TEXT NOT NULL,
    day TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('page', 'other')),
    reader BLOB NOT NULL,
    PRIMARY KEY (path, day, kind, reader)
) WITHOUT ROWID;

CREATE INDEX page_readers_by_day ON page_readers (day);

-- Each page's readers of each kind on a closed day, kept.
CREATE TABLE page_reads_daily (
    path TEXT NOT NULL,
    day TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('page', 'other')),
    readers INTEGER NOT NULL,
    PRIMARY KEY (path, day, kind)
) WITHOUT ROWID;

-- The reads of a page past its daily cap, which went uncounted, for the owner's daily
-- email; kept as long as `read_days`.
CREATE TABLE page_reads_dropped (
    path TEXT NOT NULL,
    day TEXT NOT NULL,
    dropped INTEGER NOT NULL,
    PRIMARY KEY (path, day)
) WITHOUT ROWID;
