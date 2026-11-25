-- 0.5.7's beta builds (beta.rs, BP4): a beta's signed manifests, and who downloaded what.

CREATE TABLE beta_builds (
    programme TEXT NOT NULL REFERENCES beta_programmes(id) ON DELETE CASCADE,
    build INTEGER NOT NULL,
    version TEXT NOT NULL,
    -- The manifest exactly as signed, and the beta key's signature over it.
    manifest TEXT NOT NULL,
    signature TEXT NOT NULL,
    published_by TEXT NOT NULL,
    published_at INTEGER NOT NULL,
    -- Retired: no longer handed out (members go back to the build before, if any).
    retired_at INTEGER,
    PRIMARY KEY (programme, build)
);

-- Each download link handed out: kept 90 days.
CREATE TABLE beta_downloads (
    id INTEGER PRIMARY KEY,
    programme TEXT NOT NULL,
    build INTEGER NOT NULL,
    identity TEXT NOT NULL,
    path TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX beta_downloads_by_member ON beta_downloads (programme, identity, at);
