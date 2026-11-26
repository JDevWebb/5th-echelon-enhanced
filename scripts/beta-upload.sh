#!/bin/sh
# Uploads a signed beta build's files to the betas' bucket (0.5.7's beta programme; the process
# agreed with 5ee-dedicated, docs/0.5.7-plan.md), at <programme>/<build>/<path>: tools/beta-tool,
# built and run in Docker, with the folder and manifest read-only. Every file is checked against
# the signed manifest first; nothing goes up if one differs.
#
#   scripts/beta-upload.sh <build folder> <manifest.json>
#
# The write key (an R2 token with Object Write on the betas' bucket only, the user's; the
# coordinator's own key only reads) is read from BETA_UPLOAD_ENV (default
# ~/.config/5th-echelon-release/beta-upload.env, mode 600), never printed:
#   FE_BETA_UPLOAD_R2_ENDPOINT=https://<account id>.r2.cloudflarestorage.com
#   FE_BETA_UPLOAD_R2_BUCKET=<the betas' bucket>
#   FE_BETA_UPLOAD_R2_KEY_ID=...
#   FE_BETA_UPLOAD_R2_SECRET=...
# A lab's bucket (its own S3 store on a private Docker network): BETA_UPLOAD_NETWORK=<network>
# runs the upload on that network, and FE_BETA_UPLOAD_R2_LAB_PLAIN_HTTP=1 in the env file takes
# its http:// endpoint.
set -eu
cd "$(dirname "$0")/.."
FOLDER=${1:?usage: scripts/beta-upload.sh <build folder> <manifest.json>}
MANIFEST=${2:?usage: scripts/beta-upload.sh <build folder> <manifest.json>}
ENV_FILE=${BETA_UPLOAD_ENV:-$HOME/.config/5th-echelon-release/beta-upload.env}
die() { echo "error: $*" >&2; exit 1; }
[ -d "$FOLDER" ] || die "no build folder at $FOLDER"
[ -f "$MANIFEST" ] || die "no manifest at $MANIFEST"
[ -f "$MANIFEST.sig" ] || die "$MANIFEST isn't signed yet: scripts/sign-beta.sh $MANIFEST"
[ -f "$ENV_FILE" ] || die "no write key at $ENV_FILE (see this script's head)"
FOLDER=$(cd "$FOLDER" && pwd)
MDIR=$(cd "$(dirname "$MANIFEST")" && pwd)
MNAME=$(basename "$MANIFEST")
IMAGE=fes-build:local
docker build -q -t "$IMAGE" -f build/Dockerfile . >/dev/null
# Under the checkout, not /tmp: the Docker daemon may be the host's (a dev container), which sees
# the checkout at the same path but not this machine's /tmp.
mkdir -p target && work=$(mktemp -d "$PWD/target/beta-XXXXXX")
trap 'rm -rf "$work"' EXIT
OWNER="$(id -u):$(id -g)"
docker run --rm -v "$PWD":/src:ro -w /src -e CARGO_TARGET_DIR=/tmp/target -e OWNER="$OWNER" -v "$work":/out \
  "$IMAGE" sh -c 'cargo build -q --locked --release -p beta-tool && cp /tmp/target/release/beta-tool /out/ && chown "$OWNER" /out/beta-tool'
docker run --rm ${BETA_UPLOAD_NETWORK:+--network "$BETA_UPLOAD_NETWORK"} --read-only --user "$OWNER" --cap-drop ALL --security-opt no-new-privileges --env-file "$ENV_FILE" \
  -v "$work/beta-tool":/beta-tool:ro -v "$FOLDER":/build:ro -v "$MDIR":/manifest:ro \
  "$IMAGE" /beta-tool upload /build "/manifest/$MNAME"
