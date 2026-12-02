-- The Crashes page and the alerts read session_events by kind over a range of time
-- (crashes.rs): an index on both, so a kind's rows aren't found among every event's.
CREATE INDEX IF NOT EXISTS idx_session_events_kind_at ON session_events (kind, at);
