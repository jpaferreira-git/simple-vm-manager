#!/usr/bin/env bash
# Signs a release's Linux archive with the project's key, after GitHub Actions has published it.
# The app installs an update only when its signature is good, so a version is offered to
# everyone only after this has run. Run it on the PC that keeps the key:
#
#   tools/sign-release.sh v1.33.0
#
# It needs gh (signed in) and minisign (pacman -S minisign; or rsign, from cargo install
# rsign2: the same keys and signatures). The key is
# ~/.minisign/simple-vm-manager.key (or $SVM_SIGNING_KEY): keep a copy of it somewhere safe,
# because without it no new version can be installed by the app's updater.
set -euo pipefail

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "usage: $0 vX.Y.Z" >&2; exit 2; }
REPO=jpaferreira-git/simple-vm-manager
ASSET=simple-vm-manager-linux-x86_64.tar.gz
KEY="${SVM_SIGNING_KEY:-$HOME/.minisign/simple-vm-manager.key}"
PUB="${KEY%.key}.pub"
# what the app checks: this name, this version, this file (src/update.rs, signed_for)
COMMENT="simple-vm-manager $tag $ASSET"

[[ -f "$KEY" ]] || { echo "No signing key at $KEY" >&2; exit 1; }
if command -v minisign >/dev/null; then
  sign()   { minisign -S -s "$KEY" -t "$COMMENT" -x "$2" -m "$1" >/dev/null; }
  verify() { minisign -V -q -p "$PUB" -x "$2" -m "$1"; }
elif command -v rsign >/dev/null; then
  sign()   { rsign sign -W -s "$KEY" -t "$COMMENT" -x "$2" "$1" >/dev/null; }
  verify() { rsign verify -q -p "$PUB" -x "$2" "$1"; }
else
  echo "Neither minisign nor rsign is installed (pacman -S minisign)" >&2; exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# the archive the release has, put there by the build (GitHub Actions), not by a person
info=$(gh api "repos/$REPO/releases/tags/$tag" \
  --jq ".assets[] | select(.name == \"$ASSET\") | [.uploader.login, (.digest // \"\")] | @tsv")
[[ -n "$info" ]] || { echo "$tag has no $ASSET yet: wait for the build to finish" >&2; exit 1; }
IFS=$'\t' read -r uploader digest <<<"$info"
[[ "$uploader" == "github-actions[bot]" ]] || { echo "$ASSET was uploaded by $uploader, not by the build: not signing it" >&2; exit 1; }

gh release download "$tag" -R "$REPO" -p "$ASSET" -D "$work"
sum=$(sha256sum "$work/$ASSET" | cut -d' ' -f1)
if [[ -n "$digest" && "$digest" != "sha256:$sum" ]]; then
  echo "The download doesn't match GitHub's checksum ($digest): not signing it" >&2
  exit 1
fi

sign "$work/$ASSET" "$work/$ASSET.minisig"
if [[ -f "$PUB" ]]; then verify "$work/$ASSET" "$work/$ASSET.minisig"; fi
gh release upload "$tag" -R "$REPO" --clobber "$work/$ASSET.minisig"

echo "Signed $tag: $ASSET (sha256 $sum)"
