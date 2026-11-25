-- 0.5.7's beta programme (beta.rs): players ask to join a beta from the launcher, admins
-- approve them, and approved members get its builds and its test server.

-- A beta, e.g. "dedicated" (the dedicated host's live tests).
CREATE TABLE beta_programmes (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    -- What the launcher shows about it.
    description TEXT NOT NULL DEFAULT '',
    -- open (takes requests), closed (no new requests), ended (members back to normal play).
    state TEXT NOT NULL DEFAULT 'closed',
    -- Active members at most; approved requests past it wait in line.
    capacity INTEGER NOT NULL DEFAULT 20,
    -- The member server that is its test domain: it lets in active members only.
    server_id TEXT REFERENCES servers(id) ON DELETE SET NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- A player's request to join, with the form's answers.
CREATE TABLE beta_requests (
    id INTEGER PRIMARY KEY,
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    name TEXT NOT NULL,
    answers TEXT NOT NULL,
    -- pending, approved (a member now), waiting (approved, in line for a place), offered (a
    -- place offered, until offered_until), declined, withdrawn, lapsed (an offer not taken).
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    decided_by TEXT,
    decided_at INTEGER,
    reason TEXT NOT NULL DEFAULT '',
    offered_until INTEGER
);
CREATE INDEX beta_requests_by_identity ON beta_requests (identity, programme);
CREATE INDEX beta_requests_by_state ON beta_requests (programme, state, decided_at);

-- Approved players.
CREATE TABLE beta_members (
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    name TEXT NOT NULL,
    -- active, paused (kept, no access), left (by the player), removed (by an admin).
    state TEXT NOT NULL,
    since INTEGER NOT NULL,
    changed_at INTEGER NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    -- Last seen online on the programme's server (the activity rule).
    last_seen INTEGER,
    -- When they were told their place goes if they don't play (the activity rule).
    warned_at INTEGER,
    -- Away until this time: the activity rule waits.
    away_until INTEGER,
    PRIMARY KEY (programme, identity)
);
