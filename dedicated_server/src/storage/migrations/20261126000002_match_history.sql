-- Match data retention (0.5.7, docs: the user's rule of 26 Nov): a permanent history of each
-- match of two players or more and each player's time in it, written as their stints close (R2),
-- so the hours can be audited and recomputed after the live session rows are gone. Kept with no
-- time limit: an admin deletes a match (the coordinator's `delete_match` action), and a player's
-- rows go with their account.
CREATE TABLE match_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The session's id (ids are reused, so with when it was made).
    game_id INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    -- The last stint's end so far: the match's end once it's over.
    ended_at INTEGER NOT NULL,
    peak_players INTEGER NOT NULL,
    private INTEGER NOT NULL DEFAULT 0,
    -- The room's attributes as the game set them (mode, map...).
    attributes TEXT NOT NULL DEFAULT '',
    UNIQUE (game_id, started_at)
);
CREATE TABLE match_history_players (
    match_id INTEGER NOT NULL REFERENCES match_history(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    -- Their time in it, all stints.
    seconds INTEGER NOT NULL,
    stints INTEGER NOT NULL,
    PRIMARY KEY (match_id, user_id)
);
CREATE INDEX match_history_players_user ON match_history_players (user_id);
