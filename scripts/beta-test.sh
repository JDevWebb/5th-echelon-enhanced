#!/usr/bin/env bash
# The beta programme end to end (0.5.7's bot scenarios), in containers: a coordinator and a beta's
# test server, and testbot players as its members' launchers and games act. The admins' side
# (the programme, its builds, members and a playtest) is written to the coordinator's database
# as the admin UI would leave it; the rest goes the way it does for real.
#
#   1. a staged rollout: a build for half the members, by the hash of who they are and the build,
#      the same answer each time (the launcher's POST /v1/beta/<p>/build, signed)
#   2. an automatic pull: crashes from a member's game through the server break the programme's
#      pull rule, the build is retired with the reason, and members are given the one before
#   3. a bug report with its replay: a member's game reports a bug, then sends its match's
#      recording; the Beta page's inbox has the report, opening at that recording
#   4. a playtest end to end: one under way reaches the server with the next heartbeat; a member's
#      game is told it's under way; the server's bot manager starts the bots it asks for
#
#   scripts/beta-test.sh <folder with dedicated_server, testbot and coordinator, in the build image>
#
# Used by `build/build.sh beta-test`.
set -euo pipefail
bin=${1:?folder with dedicated_server, testbot and coordinator}
image=${IMAGE:-fes-build:local}
# Where the containers find the programs: the build volume (build.sh), or BIN_MOUNT (CI).
mount=${BIN_MOUNT:--v fes-target:/target:ro}
net=fes-beta-test
cleanup() { docker rm -f fes-beta-coord fes-beta-server >/dev/null 2>&1 || true; docker network rm "$net" >/dev/null 2>&1 || true; }
trap cleanup EXIT
cleanup
docker network create "$net" >/dev/null
rc=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; rc=1; }

docker run -d --name fes-beta-coord --network "$net" $mount "$image" \
  bash -c "mkdir -p /srv/c && exec $bin/coordinator --listen 0.0.0.0:8700 --data /srv/c --check-private-hosts >/srv/c/log 2>&1" >/dev/null
for _ in $(seq 100); do docker exec fes-beta-coord test -s /srv/c/join-token.txt 2>/dev/null && break; sleep 0.2; done
token=$(docker exec fes-beta-coord cat /srv/c/join-token.txt | tr -d '[:space:]')
coord=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" fes-beta-coord)

# The beta's test server, and beside it its bot manager (BP14), whose bots here only note that
# they were started (each line: the playtest, then its arguments).
docker run -d --name fes-beta-server --network "$net" $mount "$image" bash -c "
  set -e; mkdir -p /srv/fe && cd /srv/fe && cp $bin/dedicated_server .
  printf '#!/bin/sh\necho \"\$FE_PLAYTEST \$*\" >> /srv/fe/bots-ran.txt\nexec sleep 600\n' > bot.sh
  ./dedicated_server >gen.log 2>&1 & gen=\$!
  for _ in \$(seq 100); do [ -s service.toml ] && break; sleep 0.1; done
  sleep 0.3; kill \$gen 2>/dev/null || true; wait \$gen 2>/dev/null || true
  grep -q '^\[federation\]' service.toml || printf '\n[federation]\ncoordinator = \"http://$coord:8700\"\njoin_token = \"$token\"\nname = \"Beta server\"\nregion = \"Test\"\nallow_http = true\n' >> service.toml
  while true; do ./dedicated_server --public-address \$(hostname -i | cut -d' ' -f1) >>server.log 2>&1 || sleep 1; done
" >/dev/null
srv=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" fes-beta-server)
start_bots() { docker exec -d fes-beta-server sh -c 'cd /srv/fe && exec ./dedicated_server --beta-bots "sh /srv/fe/bot.sh" >>bots.log 2>&1'; }

client() { docker run --rm --network "$net" $mount "$image" "$@"; }
tb() { client "$bin/testbot" --server "$srv" "$@"; }
db() { docker exec "$1" python3 -c "import sqlite3,sys; r=sqlite3.connect(sys.argv[1]).execute(sys.argv[2]).fetchone(); print('' if r is None else r[0])" "$2" "$3"; }
coord_db() { db fes-beta-coord /srv/c/coordinator.db "$1"; }
coord_write() { docker exec fes-beta-coord python3 -c "import sqlite3,sys; c=sqlite3.connect('/srv/c/coordinator.db'); r=c.execute(sys.argv[1]).fetchone(); c.commit(); print('' if r is None else r[0])" "$1"; }
now() { date +%s; }
# wait_for <seconds> <command...>: until the command succeeds
wait_for() { local n=$1; shift; for _ in $(seq "$n"); do "$@" >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }

for _ in $(seq 60); do
  server_id=$(coord_db "SELECT id FROM servers WHERE json_extract(listing, '$.name') = 'Beta server'")
  [ -n "$server_id" ] && break; sleep 1
done
[ -n "${server_id:-}" ] || { echo "FAIL the beta's server never joined"; docker exec fes-beta-server tail -20 /srv/fe/server.log; exit 1; }

echo "--- members"
run=$(printf '%04d' $((RANDOM % 10000)))
names=()
declare -A ident
for i in 1 2 3 4 5 6; do
  name="Bt${run}m$i"
  ident[$name]=$(tb beta member "$name" | tail -1)
  names+=("$name")
done
# Members have no game folder: the server takes them as listed bots for the files check only
# (they're let in as members by their identity).
docker exec fes-beta-server sh -c "printf '%s\n' ${names[*]} > /srv/fe/beta-bot-accounts.txt"
# The server sends its players to the coordinator as it starts.
docker exec fes-beta-server sh -c 'pkill -f "^./dedicated_server --public-address" || true'
linked=0
for _ in $(seq 60); do
  linked=$(coord_db "SELECT COUNT(*) FROM players WHERE server_id = '$server_id' AND name LIKE 'Bt${run}m%' AND identity IS NOT NULL")
  [ "${linked:-0}" -ge 6 ] && break; sleep 1
done
[ "${linked:-0}" -ge 6 ] && pass "six members' accounts, with their identities, reached the coordinator" || { fail "members' accounts at the coordinator: ${linked:-0}"; exit 1; }
start_bots

t=$(now)
manifest() { # manifest <build>
  printf '{"programme":"bt","build":%s,"version":"bt-%s","domain":"beta.test","files":[{"path":"src/SYSTEM/uplay_r1_loader.dll","sha256":"%s","size":1000,"kind":"dll"}],"game_files":[]}' \
    "$1" "$1" "$(printf '%064d' "$1")"
}
coord_write "INSERT INTO beta_programmes (id, name, state, capacity, server_id, created_by, created_at, pull_rule, rollout_hours)
             VALUES ('bt', 'Bot test', 'open', 20, '$server_id', 'test', $t, '{\"crashes_per_10h\":1,\"after_hours\":0.1}', 24)" >/dev/null
for name in "${names[@]}"; do
  coord_write "INSERT INTO beta_members (programme, identity, name, state, since, changed_at) VALUES ('bt', '${ident[$name]}', '$name', 'active', $t, $t)" >/dev/null
done
coord_write "INSERT INTO beta_builds (programme, build, version, manifest, signature, published_by, published_at, share)
             VALUES ('bt', 1, 'bt-1', '$(manifest 1)', 'test', 'test', $((t - 7200)), 100)" >/dev/null
told() { docker exec fes-beta-server python3 -c "import json,sys; b=json.load(open('/srv/fe/beta.json')); sys.exit(0 if b.get('programme') == 'bt' and len(b.get('members', [])) == 6 else 1)"; }
wait_for 90 told && pass "the server is the beta's test server, with its six members (next heartbeat)" || fail "the server never heard of the beta"

echo "--- 1. a staged rollout"
coord_write "INSERT INTO beta_builds (programme, build, version, manifest, signature, published_by, published_at, share)
             VALUES ('bt', 2, 'bt-2', '$(manifest 2)', 'test', 'test', $((t - 900)), 50)" >/dev/null
build_of() { # build_of <member>: the build the coordinator gives them now
  local body; body=$(tb beta sign-build "$1" bt "$coord:8700" | tail -1)
  client curl -s -X POST -H 'content-type: application/json' --data "$body" "http://$coord:8700/v1/beta/bt/build" | python3 -c "import json,sys; print(json.load(sys.stdin).get('build'))"
}
in_share() { python3 -c "import hashlib,sys; d=hashlib.sha256(f'{sys.argv[1]}\n2'.encode()).digest(); sys.exit(0 if int.from_bytes(d[:2],'big') % 100 < 50 else 1)" "$1"; }
right=0; got2=0
for name in "${names[@]}"; do
  first=$(build_of "$name"); again=$(build_of "$name")
  if in_share "${ident[$name]}"; then want=2; else want=1; fi
  [ "$first" = "$want" ] && [ "$again" = "$want" ] && right=$((right + 1))
  [ "$first" = 2 ] && got2=$((got2 + 1))
done
[ "$right" -eq 6 ] && pass "build 2 went to the $got2 of 6 members its 50% share picks, the others kept build 1, the same each time" \
  || fail "the staged rollout: $right of 6 members given the build their share says"

echo "--- 2. an automatic pull"
coord_write "UPDATE beta_builds SET share = 100 WHERE programme = 'bt' AND build = 2" >/dev/null
m1="${names[0]}"
pid=$(coord_db "SELECT id FROM players WHERE server_id = '$server_id' AND name = '$m1'")
# Twelve minutes of play on build 2 (0.2 h: past the rule's 0.1), then two crashes from the game.
coord_write "INSERT INTO play_sessions (server_id, id, player, started, ended) VALUES ('$server_id', 900001, $pid, $(($(now) - 720)), $(($(now) - 5)))" >/dev/null
tb beta crash "$m1" 2 >/dev/null || fail "the crashes weren't taken"
pulled() { [ -n "$(coord_db "SELECT pulled_reason FROM beta_builds WHERE programme = 'bt' AND build = 2 AND retired_at IS NOT NULL")" ]; }
if wait_for 150 pulled; then
  pass "build 2 was pulled: $(coord_db "SELECT pulled_reason FROM beta_builds WHERE programme = 'bt' AND build = 2")"
  back=$(build_of "${names[1]}")
  [ "$back" = 1 ] && pass "members are given build 1 again" || fail "after the pull a member was given build ${back:-none}"
else
  fail "build 2 wasn't pulled: $(coord_db "SELECT COUNT(*) FROM session_events WHERE server_id = '$server_id' AND kind = 'crash'") crashes at the coordinator"
fi

echo "--- 3. a bug report with its replay"
m2="${names[1]}"
recording=$(tb beta bug "$m2" 0 | tail -1)
filed() { [ "$(coord_db "SELECT COUNT(*) FROM beta_feedback WHERE programme = 'bt' AND kind = 'bug' AND name = '$m2'")" = 1 ]; }
linked_rec() {
  [ "$(coord_db "SELECT json_extract(e.detail, '$.id') FROM beta_feedback f JOIN session_events e
                 ON e.server_id = f.server_id AND e.player = f.player AND e.kind = 'recording' AND e.at BETWEEN f.at AND f.at + 14400
                 WHERE f.programme = 'bt' AND f.name = '$m2' ORDER BY e.at LIMIT 1")" = "$recording" ]
}
if wait_for 60 filed && wait_for 60 linked_rec; then
  pass "the bug report reached the Beta page's inbox ($(coord_db "SELECT 'build ' || build || ', ' || category || ', ' || severity || ', at ' || replay_at || ' s' FROM beta_feedback WHERE name = '$m2'")), opening at recording $recording"
else
  fail "the bug report: filed $(coord_db "SELECT COUNT(*) FROM beta_feedback WHERE name = '$m2'"), recording ${recording:-none}"
fi

echo "--- 4. a playtest"
id=$(coord_write "INSERT INTO beta_playtests (programme, starts_at, minutes, modes, maps, what, min_players, bots, switches, created_by, created_at)
                  VALUES ('bt', $(($(now) - 30)), 30, 'svm', '', 'Bot scenario playtest', 0, 2, '{\"test_switch\":\"on\"}', 'test', $(now)) RETURNING id")
on_server() { docker exec fes-beta-server python3 -c "import json,sys; p=json.load(open('/srv/fe/beta.json')).get('playtest') or {}; sys.exit(0 if p.get('id') == $id else 1)"; }
if wait_for 90 on_server; then
  pass "playtest $id reached the server with a heartbeat"
  info=$(tb beta info "${names[2]}" | tail -1)
  echo "$info" | python3 -c "import json,sys; i=json.load(sys.stdin); sys.exit(0 if i['playtest_now'] and i['beta'] else 1)" \
    && pass "a member's game is told the playtest is under way: $info" || fail "a member's beta info: $info"
  bots() { [ "$(docker exec fes-beta-server sh -c "grep -c '^$id .*--name Bot-' /srv/fe/bots-ran.txt 2>/dev/null")" -ge 2 ]; }
  wait_for 60 bots && pass "the bot manager started the playtest's two bots: $(docker exec fes-beta-server sh -c 'cut -d" " -f2- /srv/fe/bots-ran.txt | sort -u | tr "\n" " "')" \
    || { fail "the playtest's bots weren't started"; docker exec fes-beta-server sh -c 'tail -5 /srv/fe/bots.log; cat /srv/fe/beta-bots.json 2>/dev/null'; }
else
  fail "playtest $id never reached the server"
fi

if [ "$rc" -ne 0 ]; then
  echo "--- the coordinator's log"; docker exec fes-beta-coord tail -30 /srv/c/log
  echo "--- the server's log"; docker exec fes-beta-server tail -40 /srv/fe/server.log
fi
exit "$rc"
