-- 0.5.7's BP23: each member's marked copy of a beta build's file with a slot, made once when
-- they first ask for the build's files and kept in the betas' bucket at `object`. A leaked file's
-- mark names the member by its nonce (and its MAC proves the coordinator made it).
CREATE TABLE beta_marks (
    programme TEXT NOT NULL,
    build INTEGER NOT NULL,
    identity TEXT NOT NULL,
    path TEXT NOT NULL,
    -- The mark's nonce, hex.
    nonce TEXT NOT NULL UNIQUE,
    -- The marked copy's SHA-256, as the member's manifest gives it.
    sha256 TEXT NOT NULL,
    object TEXT NOT NULL,
    made_at INTEGER NOT NULL,
    PRIMARY KEY (programme, build, identity, path)
);
