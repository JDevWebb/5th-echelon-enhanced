-- 0.5.7's BP7: members' feedback on a beta's builds, from the launcher's Settings › Beta testing,
-- each with the build it's about. Admins read it on the Beta page; an answer goes to the player's
-- Support conversation.
CREATE TABLE beta_feedback (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    name TEXT NOT NULL,
    build INTEGER NOT NULL,
    at INTEGER NOT NULL,
    text TEXT NOT NULL,
    -- open, answered or resolved.
    state TEXT NOT NULL DEFAULT 'open',
    handled_by TEXT,
    handled_at INTEGER
);
CREATE INDEX beta_feedback_programme ON beta_feedback (programme, state, at);
