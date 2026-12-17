#!/usr/bin/env bash
# Moves main on to the next -dev version after a release. scripts/release.sh
# does this itself once the release is signed; this is for when it didn't get
# that far, e.g. the release workflow failed the first time and sign-release.sh
# was run by hand once the workflow had been re-run. release.toml then still
# names the release, so every build says it is that release instead of the
# next -dev version.
#
#   scripts/next-dev.sh
#
# Turns the released version in release.toml (0.5.9) into the next patch's
# -dev version (0.5.10-dev), commits it ("Version 0.5.10-dev") and pushes
# main, as the end of release.sh does. Refuses unless main is clean, has
# nothing from GitHub it hasn't got, and the release is published (not a
# draft). Does nothing when release.toml is already a -dev version.
set -euo pipefail
cd "$(dirname "$0")/.."
REPO=${REPO:-JDevWebb/5th-echelon-enhanced}
PUSH_URL=${PUSH_URL:-https://github.com/$REPO.git}
die() { echo "error: $*" >&2; exit 1; }
say() { printf '\n\033[1m==> %s\033[0m\n' "$*"; }

say "Checking main"
[ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "not on main"
[ -z "$(git status --porcelain)" ] || die "the working tree has changes; commit or stash them"
current=$(sed -n 's/^version = "\(.*\)"$/\1/p' release.toml)
[ -n "$current" ] || die "no version in release.toml"
case "$current" in
  *-dev)
    echo "release.toml is already $current; nothing to do."
    exit 0 ;;
  *-*)
    die "release.toml is $current, a pre-release; a pre-release isn't followed by a -dev version" ;;
esac
grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' <<<"$current" \
  || die "release.toml's version $current isn't a version like 0.5.9"
git fetch -q "$PUSH_URL" main
remote=$(git rev-parse FETCH_HEAD)
git merge-base --is-ancestor "$remote" HEAD || die "GitHub's main has commits this one hasn't; pull first"
draft=$(gh release view "v$current" --repo "$REPO" --json isDraft --jq .isDraft) \
  || die "no GitHub release v$current; sign and publish it first (scripts/sign-release.sh v$current)"
[ "$draft" = false ] \
  || die "GitHub release v$current is still a draft; sign and publish it first (scripts/sign-release.sh v$current)"

IFS=. read -r major minor patch <<<"$current"
next="$major.$minor.$((patch + 1))-dev"
say "Moving main on to $next"
sed -i.bak "s/^version = \".*\"$/version = \"$next\"/" release.toml && rm -f release.toml.bak
grep -qx "version = \"$next\"" release.toml || die "couldn't set the version in release.toml"
git commit -q -m "Version $next" release.toml
git push "$PUSH_URL" HEAD:refs/heads/main
say "release.toml: $current -> $next, pushed to main"
