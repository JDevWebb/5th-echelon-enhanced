-- 0.5.7's BP18: switches for the beta server's host behaviour (hit refereeing, timeouts, a rule's
-- variant...), set on the Beta page per programme: a JSON object of name -> string. The beta's
-- test server gets them with its heartbeat answer; the dedicated host reads them at each room's
-- start. Live servers have none.
ALTER TABLE beta_programmes ADD COLUMN switches TEXT NOT NULL DEFAULT '{}';
