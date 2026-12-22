#!/usr/bin/env bash
# Rewrites the "## Download" section of a GitHub Release from its assets.
#
# dist writes that section from its own artifacts only, before the
# post-announce jobs upload the .deb and .rpm packages, so it lists the musl
# archives alone. This script lists every asset of the release instead: one row
# per file, with a link to the file's `<file>.sha256` when the release has one
# (the .sha256 files themselves are not given rows of their own). Everything
# before the section is kept; everything after it, up to the next `## `
# heading, is replaced.
#
# Usage: release-downloads.sh <tag> <owner/repo>
# Needs: gh (authenticated with write access to the release) and jq.

set -euo pipefail

TAG="$1"
REPO="$2"
VERSION="${TAG#v}"
BASE="https://github.com/${REPO}/releases/download/${TAG}"

# Describes the platform or role of one asset by its file name.
platform_of() {
  case "$1" in
    *-x86_64-unknown-linux-musl.tar.xz) echo "Linux x86_64, static binary" ;;
    *-aarch64-unknown-linux-musl.tar.xz) echo "Linux ARM64, static binary" ;;
    *_amd64.deb) echo "Debian and Ubuntu, x86_64" ;;
    *_arm64.deb) echo "Debian and Ubuntu, ARM64" ;;
    *.x86_64.rpm) echo "Fedora, RHEL and openSUSE, x86_64" ;;
    *.aarch64.rpm) echo "Fedora, RHEL and openSUSE, ARM64" ;;
    source.tar.gz) echo "Source code" ;;
    sha256.sum) echo "SHA-256 checksums of the static binaries and the source code" ;;
    dist-manifest.json) echo "Release manifest" ;;
    *) echo "-" ;;
  esac
}

# Orders the rows: archives, packages, source, then the rest.
rank_of() {
  case "$1" in
    *.tar.xz) echo 1 ;;
    *.deb) echo 2 ;;
    *.rpm) echo 3 ;;
    source.tar.gz) echo 4 ;;
    sha256.sum) echo 5 ;;
    *) echo 6 ;;
  esac
}

ASSETS="$(gh release view "$TAG" --repo "$REPO" --json assets --jq '.assets[].name')"

# One line per row: "<rank>|<name>|<markdown row>", sorted, then the prefix cut.
ROWS=""
while IFS= read -r NAME; do
  [ -z "$NAME" ] && continue
  case "$NAME" in *.sha256) continue ;; esac
  CHECKSUM="-"
  if grep -qxF "${NAME}.sha256" <<<"$ASSETS"; then
    CHECKSUM="[checksum](${BASE}/${NAME}.sha256)"
  fi
  ROWS+="$(rank_of "$NAME")|${NAME}|| [${NAME}](${BASE}/${NAME}) | $(platform_of "$NAME") | ${CHECKSUM} |"$'\n'
done <<<"$ASSETS"

SECTION="## Download hearthsound ${VERSION}"$'\n\n'
SECTION+="|  File  | Platform | Checksum |"$'\n'
SECTION+="|--------|----------|----------|"$'\n'
SECTION+="$(printf '%s' "$ROWS" | sort -t'|' -k1,1n -k2,2 | cut -d'|' -f3-)"$'\n'
export SECTION

BODY="$(gh release view "$TAG" --repo "$REPO" --json body --jq .body)"
NOTES="$(mktemp)"
trap 'rm -f "$NOTES"' EXIT

# Keep what precedes the Download section and what follows it (from the next
# `## ` heading on), and put the regenerated section in its place.
awk '
  /^## Download / { print ENVIRON["SECTION"]; skipping = 1; replaced = 1; next }
  skipping && /^## / { skipping = 0; print "" }
  !skipping { print }
  END { if (!replaced) { print ""; print ENVIRON["SECTION"] } }
' <<<"$BODY" >"$NOTES"

gh release edit "$TAG" --repo "$REPO" --notes-file "$NOTES" >/dev/null
echo "release-downloads: listed $(printf '%s' "$ROWS" | grep -c .) files in ${TAG}"
