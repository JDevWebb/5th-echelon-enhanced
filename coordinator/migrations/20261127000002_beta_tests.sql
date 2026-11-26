-- 0.5.7's BP13, BP15, BP16: bug reports from the overlay, quick answers after each beta match,
-- and each build's known issues and test checklist.

-- BP16: a lead tester edits known issues and checklists (from the launcher), and approves no one.
ALTER TABLE beta_members ADD COLUMN lead INTEGER NOT NULL DEFAULT 0;

-- BP16: known issues of a programme's builds: from `build` on (0: every build), until fixed.
CREATE TABLE beta_issues (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    build INTEGER NOT NULL DEFAULT 0,
    title TEXT NOT NULL,
    workaround TEXT NOT NULL DEFAULT '',
    -- open, fixed or wontfix.
    status TEXT NOT NULL DEFAULT 'open',
    by TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX beta_issues_programme ON beta_issues (programme, build);

-- BP16: what to test on a build, and each tester's answer: works, broken or untried.
CREATE TABLE beta_checklist (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    build INTEGER NOT NULL,
    item TEXT NOT NULL,
    by TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX beta_checklist_build ON beta_checklist (programme, build);
CREATE TABLE beta_checks (
    item_id INTEGER NOT NULL REFERENCES beta_checklist(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    result TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (item_id, identity)
);

-- BP13: bug reports from the overlay go in the feedback inbox, with what was attached.
ALTER TABLE beta_feedback ADD COLUMN kind TEXT NOT NULL DEFAULT 'feedback';
ALTER TABLE beta_feedback ADD COLUMN category TEXT NOT NULL DEFAULT '';
ALTER TABLE beta_feedback ADD COLUMN severity TEXT NOT NULL DEFAULT '';
-- Where: the server, the player there, the room and round, the recording's time, the game's DX,
-- and the file check's result (BP11).
ALTER TABLE beta_feedback ADD COLUMN server_id TEXT;
ALTER TABLE beta_feedback ADD COLUMN player INTEGER;
ALTER TABLE beta_feedback ADD COLUMN room INTEGER;
ALTER TABLE beta_feedback ADD COLUMN round INTEGER;
ALTER TABLE beta_feedback ADD COLUMN replay_at REAL;
ALTER TABLE beta_feedback ADD COLUMN dx TEXT NOT NULL DEFAULT '';
ALTER TABLE beta_feedback ADD COLUMN files_ok INTEGER;
-- BP16: linked by an admin to a known issue (the tester sees it).
ALTER TABLE beta_feedback ADD COLUMN issue_id INTEGER REFERENCES beta_issues(id) ON DELETE SET NULL;

-- BP15: the three taps after a beta match, at most one a match (room, by the time it ended).
CREATE TABLE beta_ratings (
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    identity TEXT NOT NULL,
    build INTEGER NOT NULL,
    server_id TEXT NOT NULL,
    room INTEGER NOT NULL,
    at INTEGER NOT NULL,
    -- none, some or bad; yes, mostly or no; no or yes.
    lag TEXT NOT NULL DEFAULT '',
    hits TEXT NOT NULL DEFAULT '',
    broke TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (programme, identity, server_id, room)
);
