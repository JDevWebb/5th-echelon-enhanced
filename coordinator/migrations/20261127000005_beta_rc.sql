-- 0.5.7's BP21: a programme for 5th Echelon's own release candidates ("rc"), whose builds play the
-- live servers (no test server of its own): every server's build rules carry its builds and
-- members, and a live server takes an rc build from its members only, with the original files.
-- BP22: members who want it wear a tester badge (from this list, never their own say-so).
ALTER TABLE beta_programmes ADD COLUMN live INTEGER NOT NULL DEFAULT 0;
ALTER TABLE beta_members ADD COLUMN badge INTEGER NOT NULL DEFAULT 0;
