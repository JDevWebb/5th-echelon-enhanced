-- exit_crashes() asks player_reports by created_at on every /api/home and /api/crashes;
-- the existing (status, created_at) index can't serve it without a status (0.5.9).
CREATE INDEX idx_player_reports_created_at ON player_reports (created_at);
