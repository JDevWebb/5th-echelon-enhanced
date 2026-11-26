#!/bin/sh
# Signs a beta build's manifest with the beta key (0.5.7's beta programme, BP4), as the
# release key signs releases: the launcher installs a beta build only when one of
# identity::BETA_KEYS signed its manifest, exactly as published.
#
#   scripts/sign-beta.sh path/to/manifest.json
#
# Writes manifest.json.sig next to it. Publish both on the admin UI's Beta page (Builds), after
# putting the build's files in the betas' bucket at <programme>/<build>/<path>.
#
# As scripts/sign-release.sh: the signer (identity's release-sign) is built first, without the
# key; then only that binary runs, in a container with no network, the key mounted read-only and
# nothing else but a copy of the manifest. Its signature is checked against the key's public half
# before it's kept.
#
# The key lives outside the repo, in BETA_KEY (default ~/.config/5th-echelon-release/beta.key);
# make one with
#   docker run ... cargo run -p identity --bin release-sign -- keygen <file>
# and put its public half in BETA_KEYS in identity/src/lib.rs.
# Needs Docker.
set -eu
cd "$(dirname "$0")/.."
MANIFEST=${1:?usage: scripts/sign-beta.sh <manifest.json>}
KEY=${BETA_KEY:-$HOME/.config/5th-echelon-release/beta.key}
die() { echo "error: $*" >&2; exit 1; }
[ -f "$MANIFEST" ] || die "no manifest at $MANIFEST"
[ -f "$KEY" ] || die "no beta key at $KEY"
IMAGE=fes-build:local
docker build -q -t "$IMAGE" -f build/Dockerfile . >/dev/null

# Under the checkout, not /tmp: the Docker daemon may be the host's (a dev container), which sees
# the checkout at the same path but not this machine's /tmp.
mkdir -p target && work=$(mktemp -d "$PWD/target/beta-XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/sign"

# What's being signed, for a last look.
echo "The manifest:"
cat "$MANIFEST"
echo
printf 'Sign it with the beta key? [y/N] '
read -r answer
case "$answer" in y|Y) ;; *) echo "Not signed."; exit 1 ;; esac

# The signer, built without the key, from the lock file only, and from scratch.
# The steps that write run as this user: with every capability dropped, root in the container
# couldn't write to this user's folders.
OWNER="$(id -u):$(id -g)"
docker run --rm -v "$PWD":/src:ro -w /src -e CARGO_TARGET_DIR=/tmp/target -e OWNER="$OWNER" -v "$work/bin":/out \
  "$IMAGE" sh -c 'cargo build -q --locked --release -p identity --bin release-sign && cp /tmp/target/release/release-sign /out/ && chown "$OWNER" /out/release-sign'
cp "$MANIFEST" "$work/sign/manifest.json"
docker run --rm --network none --read-only --user "$OWNER" --cap-drop ALL --security-opt no-new-privileges \
  -v "$work/bin/release-sign":/release-sign:ro -v "$KEY":/key:ro -v "$work/sign":/beta \
  "$IMAGE" /release-sign sign-beta /key /beta/manifest.json
grep -Eqx '[A-Z2-7]{103}' "$work/sign/manifest.json.sig" || die "the signer wrote something that isn't a signature"
# Checked against a beta key the launcher carries.
# BETA_PUBLIC (a lab key's public half, for the lab-keys launcher only) stands in for BETA_KEYS'.
public=${BETA_PUBLIC:-$(sed -n 's/^pub const BETA_KEYS: &\[&str\] = &\["\([A-Z2-7]\{52\}\)".*/\1/p' identity/src/lib.rs | head -n 1)}
[ -n "$public" ] || die "identity/src/lib.rs has no BETA_KEYS yet: put the key's public half there first"
docker run --rm --network none -v "$work/bin/release-sign":/release-sign:ro -v "$work/sign":/beta:ro \
  "$IMAGE" /release-sign verify-beta "$public" /beta/manifest.json >/dev/null || die "the signature doesn't check with BETA_KEYS' key"
cp "$work/sign/manifest.json.sig" "$MANIFEST.sig"
echo "Signed: $MANIFEST.sig"
