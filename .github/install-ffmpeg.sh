#!/usr/bin/env bash
# Installs ffmpeg and ffprobe for a CI job, falling back when a source fails.
#
# Usage: .github/install-ffmpeg.sh <dir>
#
# Sources, tried in order until one yields working binaries:
#   1. <dir>, restored by actions/cache (key ffmpeg-n9.1-linux64-gpl).
#   2. The static BtbN build, downloaded into <dir> with retries.
#   3. The distribution package, after refreshing the package index (a stale
#      index on the runner image names superseded files the mirror no longer
#      serves) and retrying the install.
# A source counts only when `ffmpeg -version` and `ffprobe -version` run, so a
# broken cache or a truncated download falls through to the next source.
# When the static build is used, <dir> is appended to $GITHUB_PATH. When the
# package is used, <dir> is removed so actions/cache does not save an empty or
# partial directory under the key.
#
# Environment: FFMPEG_URL overrides the static build URL.
# Exits non-zero only when every source fails.
set -euo pipefail

dir=${1:?usage: install-ffmpeg.sh <dir>}
url=${FFMPEG_URL:-https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-n9.1-latest-linux64-gpl-9.1.tar.xz}
sudo=""
if [ "$(id -u)" -ne 0 ]; then
  sudo=sudo
fi

# Answers whether the ffmpeg and ffprobe in the given directory (or on PATH
# when the argument is empty) run.
works() {
  local prefix=${1:+$1/}
  "${prefix}ffmpeg" -hide_banner -version >/dev/null 2>&1 &&
    "${prefix}ffprobe" -hide_banner -version >/dev/null 2>&1
}

# Puts the static build directory on PATH for later steps.
use_static() {
  if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$dir" >>"$GITHUB_PATH"
  fi
  "$dir/ffmpeg" -hide_banner -version | head -n 1
}

if works "$dir"; then
  echo "ffmpeg: using the cached static build"
  use_static
  exit 0
fi

echo "ffmpeg: downloading the static build"
staging=$(mktemp -d)
if curl -sSfL --retry 4 --retry-all-errors --retry-delay 5 --connect-timeout 20 --max-time 300 \
  -o "$staging/ffmpeg.tar.xz" "$url" &&
  tar xJf "$staging/ffmpeg.tar.xz" -C "$staging" --strip-components=2 \
    --wildcards '*/bin/ffmpeg' '*/bin/ffprobe' &&
  works "$staging"; then
  mkdir -p "$dir"
  mv -f "$staging/ffmpeg" "$staging/ffprobe" "$dir/"
  rm -rf "$staging"
  use_static
  exit 0
fi
rm -rf "$staging"
echo "ffmpeg: the static build failed; installing the distribution package" >&2

rm -rf "$dir"
for attempt in 1 2 3; do
  if $sudo apt-get update -q &&
    $sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends --fix-missing ffmpeg &&
    works ""; then
    ffmpeg -hide_banner -version | head -n 1
    exit 0
  fi
  echo "ffmpeg: package install attempt $attempt failed" >&2
  if [ "$attempt" -lt 3 ]; then
    sleep $((attempt * 10))
  fi
done

echo "ffmpeg: every source failed" >&2
exit 1
