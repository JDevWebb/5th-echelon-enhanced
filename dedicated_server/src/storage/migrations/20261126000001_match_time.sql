-- Match time (R2, from 5ee-dedicated's spec): each account's time in matches, for the hours
-- and stone shown beside a player's name. Only matches that reached two players count.
--
-- A player's total lives on their account (users.match_seconds: the closed stints), because
-- match_players rows go with their match soon after it ends (the coordinator takes it, or the
-- cleanups). match_players keeps only the stint under way: from stint_start to seen_at, which
-- moves every minute while the match lasts.
ALTER TABLE users ADD COLUMN match_seconds INTEGER NOT NULL DEFAULT 0;
ALTER TABLE match_players ADD COLUMN stint_start INTEGER;
ALTER TABLE match_players ADD COLUMN seen_at INTEGER;
CREATE INDEX match_players_user ON match_players (user_id);

-- What history this server still holds: each finished match of two players or more that is
-- still kept counts its whole length for each of its players (generous to anyone who left
-- early). Little is kept, so hours count from this release (the release notes say so).
UPDATE users SET match_seconds = COALESCE((
    SELECT SUM(MAX(0, CAST(strftime('%s', g.destroyed_at) AS INTEGER) - CAST(strftime('%s', g.created_at) AS INTEGER)))
    FROM match_players mp JOIN game_sessions g ON g.id = mp.game_id
    WHERE mp.user_id = users.id AND g.destroyed_at IS NOT NULL AND g.peak_players >= 2), 0);

-- Hours added by hand from elsewhere (`--add-match-hours`): each file once, by its hash.
CREATE TABLE match_hours_imports (
    digest TEXT PRIMARY KEY,
    applied_at INTEGER NOT NULL,
    lines INTEGER NOT NULL
);
