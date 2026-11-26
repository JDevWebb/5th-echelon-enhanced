-- 0.5.7's BP12 (scheduled playtests), BP14 (bots fill seats) and BP20 (Discord notices).

-- BP20: the programme's private Discord webhook (kept here, never in the repo; shown to admins
-- only as set or not).
ALTER TABLE beta_programmes ADD COLUMN discord_webhook TEXT;

-- BP12: a playtest: when (UTC; the admin UI enters NZ time), how long, its modes and maps, what
-- to test, the fewest players it needs, how many seats bots fill to (BP14), its own switches
-- over the programme's (BP18), and whether it was called off.
CREATE TABLE beta_playtests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    starts_at INTEGER NOT NULL,
    minutes INTEGER NOT NULL,
    modes TEXT NOT NULL DEFAULT '',
    maps TEXT NOT NULL DEFAULT '',
    what TEXT NOT NULL DEFAULT '',
    min_players INTEGER NOT NULL DEFAULT 0,
    bots INTEGER NOT NULL DEFAULT 0,
    switches TEXT NOT NULL DEFAULT '{}',
    cancelled_at INTEGER,
    cancel_reason TEXT NOT NULL DEFAULT '',
    -- Notices sent (BP12, BP20): when scheduled, a day before, 15 minutes before.
    told_24h INTEGER NOT NULL DEFAULT 0,
    told_15m INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX beta_playtests_start ON beta_playtests (programme, starts_at);
CREATE TABLE beta_playtest_answers (
    playtest_id INTEGER NOT NULL REFERENCES beta_playtests(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    -- coming, maybe or cant.
    answer TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (playtest_id, identity)
);
