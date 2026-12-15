#!/usr/bin/env bash
# What install-server.sh writes and runs as root on a server, end to end in a throwaway
# container, from the installer's own functions:
#
# * the updater: a signed release installs and comes back healthy; one that doesn't is
#   rolled back, with the databases as they were; a bad signature, an older release and
#   a retry too soon are refused; a standby's coordinator is updated but not started;
# * backup.sh: the snapshots and the archive, restoring from either, as at a time, and from
#   another machine with the coordinator's files (docs/backups.md);
# * failover: a standby takes over a coordinator that stays down, from its snapshot;
#   the one replaced stands down when it's back; --take-over moves it back
#   (docs/failover.md);
# * a coordinator behind Cloudflare: the installer's Caddy site takes CF-Connecting-IP only
#   from Cloudflare's ranges and refuses anyone else outside them (Caddy at its pinned version).
#
# GitHub, Cloudflare's API and R2/B2 are stand-ins in the container (a test CA, a mock
# API, rclone's S3 server). rclone is downloaded at the installer's pinned version and
# checked against its checksum.
#
#   scripts/ops-test.sh <folder with a coordinator built for the container>
#
# IMAGE is the container (default fes-build:local; it needs apt, or bash, curl, python3,
# openssl, unzip, sqlite3 and ca-certificates); BIN_MOUNT as in federation-test.sh. Used by
# `build/build.sh ops-test` and CI.
# shellcheck disable=SC2034 # the installer's functions (eval'd) read the variables set here
set -euo pipefail

if [ "${1:-}" != --inside ]; then
  bin=${1:?folder with the coordinator, inside the container}
  image=${IMAGE:-fes-build:local}
  mount=${BIN_MOUNT:--v fes-target:/target:ro}
  here=$(cd "$(dirname "$0")/.." && pwd)
  # shellcheck disable=SC2086
  exec docker run --rm $mount -v "$here/scripts:/ops:ro" "$image" timeout 1200 bash /ops/ops-test.sh --inside "$bin"
fi

bin="$2"
S=/ops/install-server.sh
rc=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; rc=1; }
check() { # check "what" command...
  local what="$1"; shift
  if "$@"; then pass "$what"; else fail "$what"; fi
}
# A function of install-server.sh, as it is there: up to its closing brace, skipping the
# here-documents in it (whose lines can look like a function's end).
fn() {
  awk -v f="$1" '
    !on && $0 ~ "^" f "\\(\\) \\{$" { on = 1 }
    !on { next }
    { print }
    delim != "" { if ($0 == delim) delim = ""; next }
    match($0, /<<-?'"'"'?[A-Z_]+'"'"'?/) { d = substr($0, RSTART, RLENGTH); gsub(/[<'"'"'-]/, "", d); delim = d; next }
    $0 == "}" { exit }' "$S"
}
say() { echo "  ==> $*"; }
warn() { echo "  warning: $*"; }
die() { echo "  error: $*"; exit 1; }

# --- Tools ------------------------------------------------------------------

need=()
for c in curl python3 openssl unzip sqlite3 update-ca-certificates setsid setpriv flock age; do command -v "$c" >/dev/null || need+=("$c"); done
if [ "${#need[@]}" -gt 0 ]; then
  apt-get -qq update >/dev/null && apt-get -qq install -y --no-install-recommends curl python3 openssl unzip sqlite3 ca-certificates util-linux age >/dev/null 2>&1
fi
cd /tmp
arch=amd64; [ "$(uname -m)" = aarch64 ] && arch=arm64
eval "$(grep -E '^RCLONE_(VERSION|SHA256_(amd64|arm64))=' "$S")"
rc_sum="RCLONE_SHA256_$arch"
curl -fsSL -o rc.zip "https://github.com/rclone/rclone/releases/download/v$RCLONE_VERSION/rclone-v$RCLONE_VERSION-linux-$arch.zip"
echo "${!rc_sum}  rc.zip" | sha256sum -c --quiet - && unzip -q -j rc.zip "rclone-v$RCLONE_VERSION-linux-$arch/rclone" && install rclone /usr/local/bin/
install -m 755 "$bin/coordinator" /usr/local/bin/fes-coordinator

# The installer's settings, as it has them.
eval "$(sed -n '/^REPO=/,/^CADDY_SHA512_arm64=/p' "$S")"
# And its checks of settings (backup.sh carries a restored server's settings with them).
eval "$(grep -E '^(DOMAIN_RE|COORD_RE|IPV4_RE|NAME_RE|BOOL_RE)=' "$S")"
mkdir -p /etc/systemd/system "$ETC_DIR" "$STATE_DIR" "$PROGRAM_DIR" "$UPDATE_DIR"
# Caddy at the installer's pinned version, for the Cloudflare checks at the end (fetched now,
# before GitHub is replaced by the test's stand-in).
cf_dir=/tmp/cf
mkdir -p "$cf_dir"
caddy_arch=amd64; [ "$(uname -m)" = aarch64 ] && caddy_arch=arm64
caddy_tar="caddy_${CADDY_VERSION}_linux_${caddy_arch}.tar.gz"
curl -fsSL --retry 3 -o "$cf_dir/$caddy_tar" "https://github.com/caddyserver/caddy/releases/download/v$CADDY_VERSION/$caddy_tar"


# systemctl, for the services the tests run: a service is a program started in the
# background (its pid in /tmp/svc-NAME.pid). Every call is logged.
cat > /usr/local/bin/systemctl <<'SH'
#!/bin/bash
echo "systemctl $*" >> /tmp/systemctl.log
quiet=0; [ "${2:-}" = --quiet ] && quiet=1
unit="${*: -1}"; unit="${unit%.service}"
alive() { [ -f "/tmp/svc-$1.pid" ] && kill -0 "$(cat "/tmp/svc-$1.pid")" 2>/dev/null; }
case "$1" in
  is-active) if alive "$unit"; then [ $quiet = 1 ] || echo active; exit 0; fi; [ $quiet = 1 ] || echo inactive; exit 3 ;;
  is-enabled) [ -f "/tmp/enabled-$unit" ] ;;
  start|restart)
    [ "$1" = restart ] && /tmp/svc.sh stop "$unit"
    /tmp/svc.sh start "$unit" ;;
  stop) /tmp/svc.sh stop "$unit" ;;
  *) exit 0 ;;
esac
SH
chmod 755 /usr/local/bin/systemctl
cat > /tmp/svc.sh <<'SH'
#!/bin/bash
# svc.sh start|stop NAME: the services' commands are in /tmp/svc-NAME.cmd. Like systemd, a
# service gets none of the caller's open files (the updater's lock, say).
for fd in /proc/$$/fd/*; do fd=${fd##*/}; [ "$fd" -gt 2 ] && eval "exec $fd>&-"; done 2>/dev/null
alive() { [ -f "/tmp/svc-$1.pid" ] && kill -0 "$(cat "/tmp/svc-$1.pid")" 2>/dev/null; }
case "$1" in
  start)
    alive "$2" && exit 0
    [ -f "/tmp/svc-$2.cmd" ] || exit 0
    setsid bash "/tmp/svc-$2.cmd" >> "/tmp/svc-$2.log" 2>&1 < /dev/null & echo $! > "/tmp/svc-$2.pid"
    sleep 0.5 ;;
  stop)
    if alive "$2"; then kill -- -"$(cat "/tmp/svc-$2.pid")" 2>/dev/null || kill "$(cat "/tmp/svc-$2.pid")"; fi
    rm -f "/tmp/svc-$2.pid"; sleep 0.3 ;;
esac
SH
chmod 755 /tmp/svc.sh

# --- The updater --------------------------------------------------------------

echo "--- the updater"
# GitHub: a test CA, a certificate for github.com, and a release server on this machine.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=test-ca -keyout ca.key -out ca.crt 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=github.com -keyout gh.key -out gh.csr 2>/dev/null
printf 'subjectAltName=DNS:github.com\n' > gh.ext
openssl x509 -req -in gh.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -extfile gh.ext -out gh.crt 2>/dev/null
cp ca.crt /usr/local/share/ca-certificates/fes-test-ca.crt && update-ca-certificates >/dev/null 2>&1
echo "127.0.0.1 github.com" >> /etc/hosts
mkdir -p /tmp/www
python3 - <<'PY' &
import http.server, ssl, functools
h = functools.partial(http.server.SimpleHTTPRequestHandler, directory="/tmp/www")
h.log_message = lambda *a: None
s = http.server.ThreadingHTTPServer(("127.0.0.1", 443), h)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain("/tmp/gh.crt", "/tmp/gh.key")
s.socket = c.wrap_socket(s.socket, server_side=True)
s.serve_forever()
PY
# The release key: a test one, which install-server.sh carries in its place here.
openssl genpkey -algorithm ed25519 -out release.key 2>/dev/null
openssl genpkey -algorithm ed25519 -out other.key 2>/dev/null
REPO=test/fes
RELEASE_KEY_PEM="$(openssl pkey -in release.key -pubout)"
# The programs: a server answering /api/info (or the coordinator /v1/info) with its
# release; a broken one changes the database and answers as nothing.
cat > /tmp/fake.py <<'PY'
import http.server, json, sys
version, mode, addr, path = sys.argv[1:5]
if mode == "broken":
    open("/var/lib/5th-echelon/5th-echelon.db", "w").write("migrated by a broken release\n")
    version = "broken"
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        b = json.dumps({"version": version}, separators=(",", ":")).encode()
        self.send_response(200 if self.path == path else 404); self.end_headers(); self.wfile.write(b)
http.server.HTTPServer((addr, int(sys.argv[5])), H).serve_forever()
PY
program() { # program VERSION MODE server|coordinator
  case "$3" in
    server) printf '#!/bin/bash\nexec python3 /tmp/fake.py %s %s 127.0.0.1 /api/info 80\n' "$1" "$2" ;;
    coordinator) printf '#!/bin/bash\nexec python3 /tmp/fake.py %s %s %s /v1/info 8700\n' "$1" "$2" "$COORD_ADDR" ;;
  esac
}
release() { # release VERSION MODE [KEY]
  local d="/tmp/www/$REPO/releases/download/v$1"
  mkdir -p "$d"
  program "$1" "$2" server > "$d/dedicated_server-linux-x86_64"
  program "$1" "$2" coordinator > "$d/coordinator-linux-x86_64"
  (cd "$d" && sha256sum dedicated_server-linux-x86_64 coordinator-linux-x86_64 > SHA256SUMS)
  { printf '5th-echelon/release/v2\n%s\n' "$1"; cat "$d/SHA256SUMS"; } > /tmp/signed
  openssl pkeyutl -sign -inkey "${3:-release.key}" -rawin -in /tmp/signed -out /tmp/sig
  base32 -w0 /tmp/sig | tr -d '=' > "$d/SHA256SUMS.sig"
}
release 0.9.1 good
release 0.9.2 broken
release 0.9.3 good other.key
# What runs now: 0.9.0, the server and a standby's coordinator (installed, not running).
program 0.9.0 good server > "$PROGRAM_DIR/dedicated_server"
program 0.9.0 good coordinator > "$PROGRAM_DIR/coordinator"
chmod 755 "$PROGRAM_DIR/dedicated_server" "$PROGRAM_DIR/coordinator"
echo "exec $PROGRAM_DIR/dedicated_server" > /tmp/svc-5th-echelon.cmd
echo "exec $PROGRAM_DIR/coordinator" > /tmp/svc-5th-echelon-coordinator.cmd
echo "exec sleep 1000" > /tmp/svc-5th-echelon-standby.cmd
touch /tmp/enabled-5th-echelon-standby
mkdir -p "$COORD_DIR"
echo "the database before the update" > "$STATE_DIR/5th-echelon.db"
systemctl start 5th-echelon; systemctl start 5th-echelon-standby
release_version=0.9.0 binary="" coord_binary="" auto_update="" force_downgrade=0 work="$(mktemp -d)"
eval "$(grep -E '^version_older\(\) ' "$S")"
eval "$(fn downgrade_from)"
eval "$(fn install_updater)"
install_updater >/dev/null
update() { # update VERSION: asks for it, runs the updater, says what it recorded
  echo "$1" > "$STATE_DIR/update-request"
  : > /tmp/systemctl.log
  bash "$UPDATER" > /tmp/update.log 2>&1 || true
  echo "  $1: $(head -c 1024 "$UPDATE_DIR/update-status.json" 2>/dev/null)"
}
status_is() { [[ "$(head -c 1024 "$UPDATE_DIR/update-status.json")" == *"\"state\":\"$1\""* ]]; }
release_is() { [ "$(cat "$PROGRAM_DIR/release")" = "$1" ]; }

update 0.9.1
check "a signed release installs and comes back healthy" status_is "done"
check "  it records the release, and the one before as the oldest allowed" bash -c "[ \"\$(cat $PROGRAM_DIR/release)\" = 0.9.1 ] && [ \"\$(cat $ETC_DIR/min-release)\" = 0.9.0 ]"
check "  the server runs it" bash -c "curl -fs http://127.0.0.1/api/info | grep -q '\"version\":\"0.9.1\"'"
check "  a standby's coordinator is updated, not started" bash -c "grep -q 0.9.1 $PROGRAM_DIR/coordinator && ! systemctl is-active --quiet 5th-echelon-coordinator"
check "  the standby was stopped for it, and started again" bash -c "grep -q 'stop 5th-echelon-standby' /tmp/systemctl.log && systemctl is-active --quiet 5th-echelon-standby"
check "  the databases were copied first" test -f "$UPDATE_DIR/databases$STATE_DIR/5th-echelon.db"

update 0.9.2
check "a release that doesn't come back healthy is rolled back" status_is rolled-back
check "  the release before runs again" bash -c "[ \"\$(cat $PROGRAM_DIR/release)\" = 0.9.1 ] && curl -fs http://127.0.0.1/api/info | grep -q '\"version\":\"0.9.1\"'"
check "  with the database as it was before" bash -c "grep -q 'before the update' $STATE_DIR/5th-echelon.db"

update 0.9.2
check "the same failed release isn't tried again within the hour" bash -c "! grep -q 'stop 5th-echelon\$' /tmp/systemctl.log && [ \"\$(cat $PROGRAM_DIR/release)\" = 0.9.1 ]"

update 0.9.3
check "a release signed by another key is refused" bash -c "grep -q \"isn't signed by the release key\" $UPDATE_DIR/update-status.json && [ \"\$(cat $PROGRAM_DIR/release)\" = 0.9.1 ]"

update 0.8.0
check "a release older than the oldest allowed is refused" bash -c "grep -q \"won't install a release older than 0.9.0\" $UPDATE_DIR/update-status.json"

update 0.9.0
check "back to the release before, within the rollback window" bash -c "grep -q '\"state\":\"done\"' $UPDATE_DIR/update-status.json && [ \"\$(cat $PROGRAM_DIR/release)\" = 0.9.0 ]"
if [ "$rc" -ne 0 ]; then echo "--- the updater's last run"; cat /tmp/update.log; fi
systemctl stop 5th-echelon; systemctl stop 5th-echelon-standby

# --- backup.sh ----------------------------------------------------------------

echo "--- backup.sh"
mkdir -p /tmp/s3/live /tmp/s3/archive /tmp/s3/eu1-own
rclone --config /dev/null serve s3 /tmp/s3 --auth-key testkey,testsecret123 --addr 127.0.0.1:9000 >/tmp/s3.log 2>&1 &
# Until it answers (a fixed 3 s wasn't enough on a busy machine: curl's "couldn't connect").
for _ in $(seq 60); do curl -s -o /dev/null http://127.0.0.1:9000/ && break; sleep 0.5; done
cat > "$BACKUP_ENV" <<ENV
BACKUP_R2_ENDPOINT=http://127.0.0.1:9000
BACKUP_R2_BUCKET=live
BACKUP_R2_ACCESS_KEY_ID=testkey
BACKUP_R2_SECRET_ACCESS_KEY=testsecret123
BACKUP_B2_ENDPOINT=http://127.0.0.1:9000
BACKUP_B2_BUCKET=archive
BACKUP_B2_ACCESS_KEY_ID=testkey
BACKUP_B2_SECRET_ACCESS_KEY=testsecret123
ENV
chmod 600 "$BACKUP_ENV"
export RCLONE_CONFIG_T_TYPE=s3 RCLONE_CONFIG_T_PROVIDER=Other RCLONE_CONFIG_T_ENDPOINT=http://127.0.0.1:9000 \
  RCLONE_CONFIG_T_ACCESS_KEY_ID=testkey RCLONE_CONFIG_T_SECRET_ACCESS_KEY=testsecret123
eval "$(fn backup_name)"
eval "$(fn write_backup_script)"
# Each machine's backup.sh, as the installer writes it: eu1 runs the coordinator, na1 is
# its standby.
machine() { # machine NAME COORD_ADDR
  COORD_DIR="/var/lib/$1-coord" COORD_SERVICE="$1-coord" BACKUP_SCRIPT="/tmp/$1-backup.sh" standby_me="$1" BACKUP_STATE="/tmp/$1-bstate"
  mkdir -p "$COORD_DIR" "$BACKUP_STATE"
  touch "/etc/systemd/system/$COORD_SERVICE.service"
  write_backup_script
  echo "exec fes-coordinator --listen $2:8700 --data $COORD_DIR" > "/tmp/svc-$1-coord.cmd"
}
machine eu1 127.0.0.2
machine na1 127.0.0.3
# The game server, with its database (this machine's: eu1).
python3 -c '
import sqlite3; c = sqlite3.connect("/var/lib/5th-echelon/game.db"); c.execute("PRAGMA journal_mode=WAL")
c.execute("CREATE TABLE users (name TEXT)"); c.execute("INSERT INTO users VALUES (\"Kiwi\")"); c.commit()'
rm -f "$STATE_DIR/5th-echelon.db"; mv /var/lib/5th-echelon/game.db "$STATE_DIR/5th-echelon.db"
touch "/etc/systemd/system/$SERVICE.service"
echo "exec sleep infinity" > /tmp/svc-5th-echelon.cmd
systemctl start 5th-echelon
systemctl start eu1-coord
for _ in $(seq 50); do [ -s /var/lib/eu1-coord/join-token.txt ] && break; sleep 0.2; done
# The token is written at its start, before it listens (it has more to do first since 0.5.7):
# until it answers, or its log.
for _ in $(seq 150); do curl -s -o /dev/null http://127.0.0.2:8700/v1/info && break; sleep 0.2; done
curl -s -o /dev/null http://127.0.0.2:8700/v1/info || { echo "eu1's coordinator didn't answer:"; tail -20 /tmp/svc-eu1-coord.log; exit 1; }
token="$(cat /var/lib/eu1-coord/join-token.txt)"
curl -fs -X POST http://127.0.0.2:8700/v1/join -H 'content-type: application/json' -d "{\"token\":\"$token\",\"server_id\":\"testserver1\"}" >/dev/null
mkdir -p /var/lib/eu1-coord/reports/1 && echo "a report" > /var/lib/eu1-coord/reports/1/report.txt
users() { python3 -c 'import sqlite3,sys; print(",".join(r[0] for r in sqlite3.connect(sys.argv[1]).execute("SELECT name FROM users")))' "$STATE_DIR/5th-echelon.db"; }
kiwi_back() { [ "$(users)" = Kiwi ]; }
missing_archive_refused() { ! /tmp/eu1-backup.sh restore game --archive 2001-01-01 >/dev/null 2>&1 && kiwi_back; }
no_users() { [ -z "$(users)" ]; }
check "a snapshot of each database goes to R2, with the coordinator's files" bash -c "/tmp/eu1-backup.sh snapshot >/dev/null && [ \"\$(rclone --config /dev/null lsf -R T:live/snapshots/eu1 | grep -cE '^(game|coordinator)/[0-9]{8}T[0-9]{6}Z\.db\.gz\$')\" = 2 ] && rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files | grep -q join-token.txt"
sleep 1
/tmp/eu1-backup.sh snapshot >/dev/null
check "  and one that hasn't changed isn't sent again" bash -c "[ \"\$(rclone --config /dev/null lsf T:live/snapshots/eu1/game | wc -l)\" = 1 ]"
old="$(date -u -d '8 days ago' +%Y%m%dT%H%M%SZ).db.gz"
rclone --config /dev/null copyto "$(mktemp)" "T:live/snapshots/eu1/game/$old"
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("CREATE TABLE more (x)"); c.commit()' "$STATE_DIR/5th-echelon.db"
sleep 1
/tmp/eu1-backup.sh snapshot >/dev/null
check "  one that has is, and those over a week old go" bash -c "[ \"\$(rclone --config /dev/null lsf T:live/snapshots/eu1/game | wc -l)\" = 2 ] && ! rclone --config /dev/null lsf T:live/snapshots/eu1/game | grep -qF '$old'"
check "the coordinator's files go to R2 where it runs" bash -c "/tmp/eu1-backup.sh files >/dev/null && rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files | grep -q join-token.txt"
check "  and nowhere on a standby (it isn't running there)" bash -c "/tmp/na1-backup.sh snapshot >/dev/null && ! rclone --config /dev/null lsf T:live/live/na1 2>/dev/null | grep -q . && ! rclone --config /dev/null lsf T:live/snapshots/na1/coordinator 2>/dev/null | grep -q ."
# The coordinator's user owns its folder; the backup runs as root. Links there never take
# root's files (the backup keys) to R2, whenever they're made.
mkdir -p /var/lib/eu1-coord/reports/4 && echo "a report that goes" > /var/lib/eu1-coord/reports/4/report.txt
mkdir -p /var/lib/eu1-coord/reports/2 && ln -s /etc/5th-echelon /var/lib/eu1-coord/reports/2/keys && ln -s "$BACKUP_ENV" /var/lib/eu1-coord/reports/2/env
check "  links in the reports are copied as links, never what they point at" bash -c "/tmp/eu1-backup.sh files >/dev/null 2>&1 && rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files | grep -q report.txt && ! rclone --config /dev/null cat T:live/live/eu1/coordinator-files 2>/dev/null | grep -q BACKUP_R2"
rm -rf /var/lib/eu1-coord/reports/2 /var/lib/eu1-coord/reports/4
mv /var/lib/eu1-coord/reports /var/lib/eu1-coord/reports.real && ln -s /etc/5th-echelon /var/lib/eu1-coord/reports
check "  a reports folder that is a link isn't followed" bash -c "/tmp/eu1-backup.sh files 2>&1 | grep -q 'is a link; not backed up' && ! rclone --config /dev/null cat T:live/live/eu1/coordinator-files 2>/dev/null | grep -q BACKUP_R2"
rm /var/lib/eu1-coord/reports && mv /var/lib/eu1-coord/reports.real /var/lib/eu1-coord/reports
mkdir -p /var/lib/eu1-coord/reports/3 && echo "another report" > /var/lib/eu1-coord/reports/3/report.txt
check "  and once it's a folder again, the reports go up, the deleted one gone" bash -c "/tmp/eu1-backup.sh files >/dev/null && rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files | grep -q '^reports/3/report.txt' && ! rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files | grep -q '^reports/4/'"
check "the daily archive goes to B2" bash -c "/tmp/eu1-backup.sh archive >/dev/null && rclone --config /dev/null lsf -R T:archive | grep -q \"$(date -u +%F)-game.db.gz\""
before="$(date -u +%FT%TZ)"
sleep 2
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM users"); c.commit()' "$STATE_DIR/5th-echelon.db"
/tmp/eu1-backup.sh snapshot >/dev/null
/tmp/eu1-backup.sh restore game --time "$before" >/dev/null
check "a database restores as it was at a time" kiwi_back
check "  the one it replaced is kept beside it" bash -c "ls $STATE_DIR | grep -q before-restore"
check "a missing archive changes nothing" missing_archive_refused
/tmp/eu1-backup.sh restore game >/dev/null
check "a database restores as it is in the latest snapshot" no_users
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM users"); c.commit()' "$STATE_DIR/5th-echelon.db"
/tmp/eu1-backup.sh restore game --archive "$(date -u +%F)" >/dev/null
check "a database restores from the archive" kiwi_back

# Encrypted (docs/backups.md, Encryption): from here on, everything goes up sealed with age,
# failovers included; the key that opens them is on this machine (both standbys).
echo "--- backup.sh, encrypted"
age-keygen -o "$BACKUP_AGE_KEY" 2>/dev/null
chmod 600 "$BACKUP_AGE_KEY"
echo "BACKUP_AGE_RECIPIENT=$(age-keygen -y "$BACKUP_AGE_KEY")" >> "$BACKUP_ENV"
plain_until="$(date -u +%FT%TZ)"
sleep 2
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("INSERT INTO users VALUES (\"Sealed\")"); c.commit()' "$STATE_DIR/5th-echelon.db"
sealed_up() {
  /tmp/eu1-backup.sh snapshot 2>/tmp/snap.err >/dev/null && ! grep -q UNENCRYPTED /tmp/snap.err \
    && f="$(rclone --config /dev/null lsf T:live/snapshots/eu1/game | grep '\.db\.gz\.age$' | tail -1)" && [ -n "$f" ] \
    && [ "$(rclone --config /dev/null cat "T:live/snapshots/eu1/game/$f" | head -c 21)" = age-encryption.org/v1 ] \
    && rclone --config /dev/null lsf T:live/live/eu1 | grep -qx coordinator-files.tar.age \
    && ! rclone --config /dev/null lsf -R T:live/live/eu1/coordinator-files 2>/dev/null | grep -q .
}
check "a snapshot goes up sealed, the coordinator's files as one sealed tar (the plaintext ones gone)" sealed_up
sealed_back() { [ "$(users)" = Kiwi,Sealed ]; }
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM users"); c.commit()' "$STATE_DIR/5th-echelon.db"
/tmp/eu1-backup.sh restore game >/dev/null
check "  and restores with the key" sealed_back
# The last snapshot before encryption was taken with no users (above).
/tmp/eu1-backup.sh restore game --time "$plain_until" >/dev/null
check "  one from before encryption still restores" no_users
mv "$BACKUP_AGE_KEY" /tmp/backup.age.aside
no_key_refused() { ! /tmp/eu1-backup.sh restore game >/dev/null 2>&1 && no_users; }
check "  without the key, a sealed one is refused and nothing changes" no_key_refused
check "  the archive goes to B2 sealed (no key needed)" bash -c "/tmp/eu1-backup.sh archive >/dev/null 2>&1 && rclone --config /dev/null lsf -R T:archive | grep -q \"$(date -u +%F)-game.db.gz.age\""
mv /tmp/backup.age.aside "$BACKUP_AGE_KEY"
cp "$BACKUP_ENV" /tmp/backup.env.sealed
sed -i '/^BACKUP_AGE_RECIPIENT=/d' "$BACKUP_ENV"
n_sealed="$(rclone --config /dev/null lsf T:live/snapshots/eu1/game | wc -l)"
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("INSERT INTO users VALUES (\"Late\")"); c.commit()' "$STATE_DIR/5th-echelon.db"
check "once sealed, a backup.env without the recipient sends nothing" bash -c "! /tmp/eu1-backup.sh snapshot >/dev/null 2>&1 && ! /tmp/eu1-backup.sh files >/dev/null 2>&1 && [ \"\$(rclone --config /dev/null lsf T:live/snapshots/eu1/game | wc -l)\" = $n_sealed ]"
cp /tmp/backup.env.sealed "$BACKUP_ENV"
# A bucket each: eu1's in its own (sent to straight away, unchanged or not), na1 reading it
# with a read-only key (backup-peers.env).
rclone --config /dev/null serve s3 /tmp/s3 --read-only --auth-key peerkey,peersecret123 --addr 127.0.0.1:9001 >/tmp/s3ro.log 2>&1 &
sleep 2
sed 's/^BACKUP_R2_BUCKET=.*/BACKUP_R2_BUCKET=eu1-own/' /tmp/backup.env.sealed > "$BACKUP_ENV"
own_bucket() {
  /tmp/eu1-backup.sh snapshot >/dev/null && rclone --config /dev/null lsf T:eu1-own/snapshots/eu1/coordinator | grep -q '\.age$' \
    && rclone --config /dev/null lsf T:eu1-own/live/eu1 | grep -qx coordinator-files.tar.age
}
check "a server moved to a bucket of its own sends there straight away" own_bucket
cp /tmp/backup.env.sealed "$BACKUP_ENV"
printf 'PEER_eu1_R2_ENDPOINT=http://127.0.0.1:9001\nPEER_eu1_R2_BUCKET=eu1-own\nPEER_eu1_R2_ACCESS_KEY_ID=peerkey\nPEER_eu1_R2_SECRET_ACCESS_KEY=peersecret123\n' > "$BACKUP_PEERS_ENV"
chmod 600 "$BACKUP_PEERS_ENV"
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("DELETE FROM users"); c.commit()' "$STATE_DIR/5th-echelon.db"
late_back() { /tmp/na1-backup.sh restore game --from eu1 >/dev/null && [ "$(users)" = Late ]; }
check "--from reads another server's own bucket with its read-only key" late_back
rm -f "$BACKUP_PEERS_ENV"
systemctl stop 5th-echelon

# --- Failover -------------------------------------------------------------------

echo "--- failover"
# Cloudflare: the DNS API for one zone, and the proxy, which sends /probe/... to the
# coordinator the play.test record points at (521 when it doesn't answer).
cat > /tmp/cf.py <<'PY'
import json, http.server, urllib.request, urllib.parse
STATE = "/tmp/records.json"
ORIGIN = {"192.0.2.1": "127.0.0.2", "192.0.2.2": "127.0.0.3"}
# The matchmaking server's record is DNS only: /mm/... goes straight to where match.test points.
MM_ORIGIN = {"192.0.2.4": "127.0.0.4", "192.0.2.5": "127.0.0.5"}
def load(): return json.load(open(STATE))
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def send(self, code, body):
        b = json.dumps(body).encode()
        self.send_response(code); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        if u.path == "/control":
            return self.send(200, {"ok": True})
        if u.path.startswith("/mm/"):
            rec = [r for r in load() if r["name"] == "match.test"][0]
            try:
                with urllib.request.urlopen(f"http://{MM_ORIGIN[rec['content']]}:8080{u.path[len('/mm'):]}", timeout=3) as r:
                    return self.send(r.status, json.loads(r.read()))
            except Exception:
                return self.send(502, {"error": "no answer"})
        if u.path.startswith("/probe/"):
            rec = [r for r in load() if r["name"] == "play.test"][0]
            try:
                with urllib.request.urlopen(f"http://{ORIGIN[rec['content']]}:8700{u.path[len('/probe'):]}", timeout=3) as r:
                    return self.send(r.status, json.loads(r.read()))
            except Exception:
                return self.send(521, {"error": "Web server is down"})
        if self.headers.get("authorization") != "Bearer tok":
            return self.send(403, {"success": False, "errors": [{"code": 9109, "message": "Invalid access token"}]})
        name = urllib.parse.parse_qs(u.query).get("name", [""])[0]
        self.send(200, {"success": True, "result": [r for r in load() if r["name"] == name]})
    def do_PATCH(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        recs = load()
        for r in recs:
            if r["id"] == self.path.rsplit("/", 1)[1]: r["content"] = body["content"]
        json.dump(recs, open(STATE, "w"))
        self.send(200, {"success": True, "result": {}})
http.server.ThreadingHTTPServer(("127.0.0.1", 8443), H).serve_forever()
PY
echo '[{"id":"r1","name":"play.test","type":"A","content":"192.0.2.1","proxied":true},{"id":"r2","name":"metrics.test","type":"A","content":"192.0.2.1","proxied":true},{"id":"r3","name":"match.test","type":"A","content":"192.0.2.4","proxied":false}]' > /tmp/records.json
python3 /tmp/cf.py >/tmp/cf.log 2>&1 &
printf 'CLOUDFLARE_API_TOKEN=tok\nCLOUDFLARE_ZONE_ID=z\n' > "$STANDBY_ENV"; chmod 600 "$STANDBY_ENV"
for m in eu1:192.0.2.1:127.0.0.2 na1:192.0.2.2:127.0.0.3; do
  IFS=: read -r name ip local <<< "$m"
  cat > "/tmp/$name.conf" <<CONF
record play.test
record metrics.test
me $name
address $ip
server eu1 192.0.2.1
server na1 192.0.2.2
secrets $STANDBY_ENV
state /tmp/$name-state
service $name-coord
local http://$local:8700
database /var/lib/$name-coord/coordinator.db
backup /tmp/$name-backup.sh
api http://127.0.0.1:8443/client/v4
probe http://127.0.0.1:8443/probe/v1/info
wait 10
CONF
  echo "exec fes-coordinator standby --config /tmp/$name.conf" > "/tmp/svc-$name-standby.cmd"
done
records() { python3 -c 'import json; print(" ".join(r["content"] for r in json.load(open("/tmp/records.json")) if r["name"] != "match.test"))'; }
mm_record() { python3 -c 'import json; print([r["content"] for r in json.load(open("/tmp/records.json")) if r["name"] == "match.test"][0])'; }
servers() { curl -fs "http://$1:8700/v1/info" | python3 -c 'import json,sys; print(json.load(sys.stdin)["servers"])'; }
wait_for() { for _ in $(seq "$1"); do if eval "$2"; then return 0; fi; sleep 1; done; return 1; }
took_eu1s_data() { [ "$(servers 127.0.0.3)" = 1 ] && [ "$(cat /var/lib/na1-coord/join-token.txt)" = "$token" ] && [ -f /var/lib/na1-coord/reports/1/report.txt ]; }
moved_back() { [ "$(records)" = "192.0.2.1 192.0.2.1" ] && [ "$(servers 127.0.0.2)" = 2 ]; }
systemctl start eu1-standby; systemctl start na1-standby
sleep 5
check "the standby keeps the coordinator where its record points" bash -c "systemctl is-active --quiet eu1-coord && ! systemctl is-active --quiet na1-coord"
# eu1 goes down, machine and all.
systemctl stop eu1-standby; systemctl stop eu1-coord
check "a standby takes over a coordinator that stays down, and moves both records" wait_for 120 '[ "$(records)" = "192.0.2.2 192.0.2.2" ]'
check "  with its data, join token and reports, from its snapshot" took_eu1s_data
check "  answering through the proxy" bash -c "curl -fs http://127.0.0.1:8443/probe/v1/info | grep -q coordinator"
# eu1 comes back, its coordinator started as before failover.
systemctl start eu1-coord; systemctl start eu1-standby
check "the one replaced stands down when it's back" wait_for 40 '! systemctl is-active --quiet eu1-coord'
curl -fs -X POST http://127.0.0.3:8700/v1/join -H 'content-type: application/json' -d "{\"token\":\"$token\",\"server_id\":\"testserver2\"}" >/dev/null
/tmp/na1-backup.sh snapshot >/dev/null
systemctl stop eu1-standby
fes-coordinator standby --config /tmp/eu1.conf --take-over >/tmp/take-over.log 2>&1 || true
systemctl start eu1-standby
check "--take-over moves it back, with what changed meanwhile" moved_back
check "  and the other stands down" wait_for 40 '! systemctl is-active --quiet na1-coord'
if [ "$rc" -ne 0 ]; then
  for m in na1 eu1; do echo "--- $m standby"; tail -20 "/tmp/svc-$m-standby.log" 2>/dev/null; done
  echo "--- take-over"; cat /tmp/take-over.log
fi
# --- The matchmaking server's failover --------------------------------------------

echo "--- the matchmaking server's failover"
# Global matchmaking's phase 4: mmna1 runs the matchmaking server (id mmid1); mmeu1 is a relay
# (id relay1) standing by for it. Each machine's game server is a stand-in answering /api/info
# with the id in its folder; backup.sh is each machine's as the installer writes it.
cat > /tmp/game.py <<'PY'
import http.server, json, sys
state, addr = sys.argv[1], sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        sid = open(f"{state}/server-id.txt").read().strip()
        b = json.dumps({"id": sid, "matchmaking_seen": 1}).encode()
        self.send_response(200); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
http.server.ThreadingHTTPServer((addr, 8080), H).serve_forever()
PY
mm_machine() { # mm_machine NAME LOCAL ADDRESS ID
  local state="/var/lib/$1-game"
  STATE_DIR="$state" SERVICE="$1-game" BACKUP_SCRIPT="/tmp/$1-mmbackup.sh" standby_me="$1" BACKUP_STATE="/tmp/$1-mmbstate" COORD_DIR="/var/lib/$1-none" COORD_SERVICE="$1-none"
  mkdir -p "$state/geoip" "$BACKUP_STATE"
  echo "$4" > "$state/server-id.txt"
  for f in federation.key api.key nat.key metrics.key; do echo "$4-$f" > "$state/$f"; done
  printf '[public]\nhost = "%s"\n\n[federation]\nname = "%s server"\n' "$1.test" "$1" > "$state/service.toml"
  # The matchmaking server signs relay passes (relay-pass.key; the relays trust its key).
  if [ "$1" = mmna1 ]; then
    echo "$4-relay-pass.key" > "$state/relay-pass.key"
    printf '\n[matchmaking]\nnetwork_relays = true\n' >> "$state/service.toml"
  fi
  echo "geo" > "$state/geoip/db"
  python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("CREATE TABLE who (id TEXT)"); c.execute("INSERT INTO who VALUES (?)", (sys.argv[2],)); c.commit()' "$state/5th-echelon.db" "$4"
  touch "/etc/systemd/system/$SERVICE.service"
  write_backup_script
  echo "exec python3 /tmp/game.py $state $2" > "/tmp/svc-$1-game.cmd"
  cat > "/tmp/$1-mm.conf" <<CONF
kind matchmaking
server-id mmid1
record match.test
me $1
address $3
server mmna1 192.0.2.4
server mmeu1 192.0.2.5
secrets $STANDBY_ENV
state /tmp/$1-mmstate
service $1-game
game-state $state
local http://$2:8080
backup /tmp/$1-mmbackup.sh
api http://127.0.0.1:8443/client/v4
probe http://127.0.0.1:8443/mm/api/info
control http://127.0.0.1:8443/control
peer-scheme http
wait 10
CONF
  echo "exec fes-coordinator standby --config /tmp/$1-mm.conf" > "/tmp/svc-$1-mmstandby.cmd"
}
mm_machine mmna1 127.0.0.4 192.0.2.4 mmid1
mm_machine mmeu1 127.0.0.5 192.0.2.5 relay1
id_in() { head -c 64 "/var/lib/$1-game/server-id.txt"; }
db_of() { python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT id FROM who").fetchone()[0])' "/var/lib/$1-game/5th-echelon.db"; }
systemctl start mmna1-game; systemctl start mmeu1-game
check "the matchmaking server's key files and settings go to R2 with its snapshot, sealed" bash -c "/tmp/mmna1-mmbackup.sh snapshot >/dev/null && rclone --config /dev/null lsf T:live/live/mmna1 | grep -qx game-files.tar.age"
systemctl start mmna1-mmstandby; systemctl start mmeu1-mmstandby
sleep 5
mm_stays() { [ "$(mm_record)" = 192.0.2.4 ] && [ "$(id_in mmeu1)" = relay1 ]; }
mm_as_itself() { [ "$(id_in mmeu1)" = mmid1 ] && [ "$(db_of mmeu1)" = mmid1 ] && grep -q mmid1-federation.key /var/lib/mmeu1-game/federation.key && grep -q mmid1-relay-pass.key /var/lib/mmeu1-game/relay-pass.key && grep -qx 'network_relays = true' /var/lib/mmeu1-game/service.toml && grep -qx 'name = "mmna1 server"' /var/lib/mmeu1-game/service.toml && grep -qx 'host = "mmeu1.test"' /var/lib/mmeu1-game/service.toml; }
relay_kept() { [ "$(head -c 64 /var/lib/mmeu1-game.own/server-id.txt)" = relay1 ] && [ -f /var/lib/mmeu1-game/geoip/db ]; }
mm_moved_back() { [ "$(mm_record)" = 192.0.2.4 ] && [ "$(id_in mmna1)" = mmid1 ] && [ ! -e /var/lib/mmna1-game.own ] && ls -d /var/lib/mmna1-game.matchmaking-* >/dev/null 2>&1; }
check "the relay stands by while the matchmaking server answers" mm_stays
# mmna1 goes down, machine and all.
systemctl stop mmna1-mmstandby; systemctl stop mmna1-game
check "the relay takes over a matchmaking server that stays down, and moves its record" wait_for 120 '[ "$(mm_record)" = 192.0.2.5 ]'
check "  as the same server: its id, keys (its relay-pass key too), settings and database (this machine's [public] kept)" mm_as_itself
check "  the relay's own state kept beside it, the geolocation data carried over" relay_kept
check "  answering at its name" bash -c "curl -fs http://127.0.0.1:8443/mm/api/info | grep -q mmid1"
# mmna1 comes back with its old matchmaking server running.
systemctl start mmna1-game; systemctl start mmna1-mmstandby
check "the one replaced stops when it's back, and stays stopped" wait_for 40 '! systemctl is-active --quiet mmna1-game'
# Moving it back: a fresh snapshot where it runs, then --take-over on mmna1.
/tmp/mmeu1-mmbackup.sh snapshot >/dev/null
systemctl stop mmna1-mmstandby
fes-coordinator standby --config /tmp/mmna1-mm.conf --take-over >/tmp/mm-take-over.log 2>&1 || true
systemctl start mmna1-mmstandby
check "--take-over moves it back, the old copy set aside, not kept as a relay's" mm_moved_back
check "  and the relay becomes the relay again" wait_for 40 '[ "$(id_in mmeu1)" = relay1 ] && systemctl is-active --quiet mmeu1-game'
if [ "$rc" -ne 0 ]; then
  for m in mmna1 mmeu1; do echo "--- $m matchmaking standby"; tail -20 "/tmp/svc-$m-mmstandby.log" 2>/dev/null; done
  echo "--- take-over"; cat /tmp/mm-take-over.log
fi
systemctl stop mmna1-mmstandby; systemctl stop mmeu1-mmstandby; systemctl stop mmna1-game; systemctl stop mmeu1-game
# A matchmaking server's backup without its relay-pass key: a restore says the relays will
# refuse the new key's passes (keys::load_or_create makes one at start).
mv /var/lib/mmna1-game/relay-pass.key /tmp/relay-pass.key.aside
/tmp/mmna1-mmbackup.sh files >/dev/null 2>&1
check "a matchmaking server restored without its relay-pass key is warned about" bash -c "/tmp/mmeu1-mmbackup.sh restore game --from mmna1 --with-files 2>&1 >/dev/null | grep -q 'no relay-pass.key'"
mv /tmp/relay-pass.key.aside /var/lib/mmna1-game/relay-pass.key
/tmp/mmna1-mmbackup.sh files >/dev/null 2>&1
check "  and with it, nothing is said" bash -c "! /tmp/mmeu1-mmbackup.sh restore game --from mmna1 --with-files 2>&1 >/dev/null | grep -q 'relay-pass'"
systemctl stop mmeu1-game

# --- The coordinator behind Cloudflare ---------------------------------------------

echo "--- the coordinator behind Cloudflare"
# The installer's own site for a proxied coordinator (site_block, with --coordinator-cert), in
# Caddy at the installer's pinned version (checked against its checksum): Cloudflare's
# CF-Connecting-IP is the client's address only from Cloudflare's ranges, anyone else outside
# them is refused, and this machine's own calls keep their address. "Cloudflare" here is this
# container's address; another range stands for Cloudflare being elsewhere.
eval "$(fn site_block)"
eval "$(fn cloudflare_ranges)"
eval "$(fn coord_cert_covers)"
caddy_sum="CADDY_SHA512_$caddy_arch"
check "Caddy $CADDY_VERSION matches the installer's checksum" bash -c "printf '%s  %s\n' '${!caddy_sum}' '$cf_dir/$caddy_tar' | sha512sum -c --quiet -"
tar -xzf "$cf_dir/$caddy_tar" -C "$cf_dir" caddy
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=coord.test \
  -addext subjectAltName=DNS:coord.test,DNS:old.test -keyout "$cf_dir/coord.key" -out "$cf_dir/coord.crt" 2>/dev/null
# The coordinator: a stand-in that answers with the client address it was given.
cat > "$cf_dir/echo.py" <<'PY'
import http.server
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (self.headers.get("X-Forwarded-For") or "none").encode()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.9", 8700), H).serve_forever()
PY
python3 "$cf_dir/echo.py" & echo_pid=$!
me=$(hostname -i | awk '{print $1}')
cf_caddy() { # cf_caddy <Cloudflare's ranges>: Caddy with the installer's site for them
  [ -z "${caddy_pid:-}" ] || { kill "$caddy_pid" 2>/dev/null; wait "$caddy_pid" 2>/dev/null || true; }
  local domain="" coord_domain=coord.test coord_aliases=(old.test) COORD_CERT="$cf_dir/coord.crt" COORD_KEY="$cf_dir/coord.key" COORD_ADDR=127.0.0.9 CF_RANGES="$1"
  # Only the coordinator's site: no game domain, no admin UI (site_block's other settings unset).
  { printf '{\n\tadmin off\n\thttps_port 9443\n\thttp_port 9080\n\tskip_install_trust\n}\n'; (set +u; site_block); } > "$cf_dir/Caddyfile"
  "$cf_dir/caddy" run --config "$cf_dir/Caddyfile" --adapter caddyfile >"$cf_dir/caddy.log" 2>&1 & caddy_pid=$!
  wait_for 20 "curl -sk -o /dev/null --resolve coord.test:9443:127.0.0.1 https://coord.test:9443/"
}
seen() { # seen <connect to> [header] [name]: what the coordinator was told the client's address is
  local name="${3:-coord.test}"
  curl -sk --max-time 5 --resolve "$name:9443:$1" ${2:+-H "$2"} "https://$name:9443/" 2>/dev/null || echo refused
}
cf_caddy "$me/32"
check "from Cloudflare, the client's address is CF-Connecting-IP" test "$(seen "$me" 'CF-Connecting-IP: 198.51.100.7')" = 198.51.100.7
check "from this machine, a CF-Connecting-IP is ignored" test "$(seen 127.0.0.1 'CF-Connecting-IP: 198.51.100.7')" = 127.0.0.1
# Another name the certificate covers (its old one, while launchers move): served the same way.
check "its other name the certificate covers, behind Cloudflare too" test "$(seen "$me" 'CF-Connecting-IP: 198.51.100.8' old.test)" = 198.51.100.8
cf_caddy "203.0.113.0/24"
outside=$(seen "$me" "CF-Connecting-IP: 198.51.100.7")
check "from outside Cloudflare's ranges, refused (got $outside)" test "$outside" = refused
check "  and this machine still reaches it" test "$(seen 127.0.0.1)" = 127.0.0.1
check "  its other name refused from outside too" test "$(seen "$me" "CF-Connecting-IP: 198.51.100.7" old.test)" = refused
kill "$caddy_pid" "$echo_pid" 2>/dev/null || true
if [ "$rc" -ne 0 ]; then echo "--- caddy"; tail -20 "$cf_dir/caddy.log"; echo "--- its site"; cat "$cf_dir/Caddyfile"; fi

# The scripts the installer writes, checked like the rest (when ShellCheck is here).
if command -v shellcheck >/dev/null; then
  check "the generated updater and backup.sh pass ShellCheck" shellcheck -S warning "$UPDATER" /tmp/eu1-backup.sh
fi
exit "$rc"
