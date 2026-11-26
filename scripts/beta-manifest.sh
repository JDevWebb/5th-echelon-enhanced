#!/bin/sh
# Makes a beta build's manifest (0.5.7's beta programme; the process agreed with 5ee-dedicated,
# docs/0.5.7-plan.md): tools/beta-tool, built and run in Docker. The build's folder (laid out as it
# goes under the game folder, src/SYSTEM/...) and a game folder for --game-files are mounted
# read-only; only the manifest is written.
#
#   scripts/beta-manifest.sh <build folder> --programme dedicated --build 3 --version ded-0.1.3 \
#       --domain <beta host> [--notes "..."] [--game-files <game SYSTEM folder>] [--known-hashes <file>] \
#       [--setting DedicatedRooms=true ...] [--no-slot] [--out manifest.json]
#
# Then: scripts/sign-beta.sh manifest.json, scripts/beta-upload.sh <build folder> manifest.json,
# and publish on the admin UI's Beta page.
set -eu
cd "$(dirname "$0")/.."
FOLDER=${1:?usage: scripts/beta-manifest.sh <build folder> --programme <id> --build <n> --version <label> --domain <host> [...]}
shift
die() { echo "error: $*" >&2; exit 1; }
[ -d "$FOLDER" ] || die "no build folder at $FOLDER"
FOLDER=$(cd "$FOLDER" && pwd)
IMAGE=fes-build:local
docker build -q -t "$IMAGE" -f build/Dockerfile . >/dev/null
# Under the checkout, not /tmp: the Docker daemon may be the host's (a dev container), which sees
# the checkout at the same path but not this machine's /tmp.
mkdir -p target && work=$(mktemp -d "$PWD/target/beta-XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/out"

# The game folder (--game-files) mounted read-only at /game; the output into $work/out.
GAME=""
KNOWN=""
OUT=manifest.json
set -- "$@"
args=""
while [ $# -gt 0 ]; do
  case "$1" in
    --game-files) GAME=$(cd "$2" && pwd); args="$args --game-files /game"; shift 2 ;;
    --known-hashes) KNOWN=$(cd "$(dirname "$2")" && pwd)/$(basename "$2"); args="$args --known-hashes /known.txt"; shift 2 ;;
    --out) OUT=$2; shift 2 ;;
    *) args="$args $(printf '%s' "$1" | sed "s/'/'\\\\''/g; s/^/'/; s/\$/'/")"; shift ;;
  esac
done

OWNER="$(id -u):$(id -g)"
docker run --rm -v "$PWD":/src:ro -w /src -e CARGO_TARGET_DIR=/tmp/target -e OWNER="$OWNER" -v "$work/bin":/out \
  "$IMAGE" sh -c 'cargo build -q --locked --release -p beta-tool && cp /tmp/target/release/beta-tool /out/ && chown "$OWNER" /out/beta-tool'
eval "set -- $args"
docker run --rm --network none --user "$OWNER" --cap-drop ALL --security-opt no-new-privileges \
  -v "$work/bin/beta-tool":/beta-tool:ro -v "$FOLDER":/build:ro ${GAME:+-v "$GAME":/game:ro} ${KNOWN:+-v "$KNOWN":/known.txt:ro} -v "$work/out":/out \
  "$IMAGE" /beta-tool manifest /build --out /out/manifest.json "$@"
cp "$work/out/manifest.json" "$OUT"
echo "Wrote $OUT. Next: scripts/sign-beta.sh $OUT"
