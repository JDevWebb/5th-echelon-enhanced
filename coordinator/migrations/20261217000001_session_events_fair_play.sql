-- A player's fair-play events are read by (server_id, player, kind, last_at): a composite index
-- so the player-page query stops scanning every fair-play event (0.5.10).
CREATE INDEX IF NOT EXISTS idx_session_events_fair_play ON session_events (server_id, player, kind, last_at);
