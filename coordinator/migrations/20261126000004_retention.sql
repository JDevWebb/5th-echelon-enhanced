-- Match data retention (0.5.7, the user's rule of 26 Nov 2026): match data, replays and play time
-- are kept for fair play reviews and to improve the network, and deleted when no longer needed,
-- not after a set time. Session events older than 30 days move out of the live database into
-- compressed files in the archive bucket (so the 2-hourly snapshots don't copy them over and
-- over); this is the index of those files.
CREATE TABLE session_event_archives (
    key TEXT PRIMARY KEY,
    first_at INTEGER NOT NULL,
    last_at INTEGER NOT NULL,
    rows INTEGER NOT NULL,
    made_at INTEGER NOT NULL
);
CREATE INDEX session_event_archives_range ON session_event_archives (first_at, last_at);
