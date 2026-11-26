-- 0.5.7's BP17: each build's health, the automatic pull, staged rollouts and cohorts.

-- The pull rule (JSON: {"crashes_per_10h": 3, "after_hours": 5}; empty: none), and how long a
-- staged build waits before it goes to everyone.
ALTER TABLE beta_programmes ADD COLUMN pull_rule TEXT NOT NULL DEFAULT '';
ALTER TABLE beta_programmes ADD COLUMN rollout_hours INTEGER NOT NULL DEFAULT 24;

-- A build goes to `share` percent of members first (staged), and only to its cohort if it has
-- one (JSON: {"dx": "dx9"}, {"os": "linux"} or {"members": [identity, ...]}). Pulled: why it
-- was retired automatically.
ALTER TABLE beta_builds ADD COLUMN share INTEGER NOT NULL DEFAULT 100;
ALTER TABLE beta_builds ADD COLUMN cohort TEXT NOT NULL DEFAULT '';
ALTER TABLE beta_builds ADD COLUMN pulled_reason TEXT;
