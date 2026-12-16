#!/usr/bin/env bash
# Prepare the public Tempus snapshot without touching an owner's separate Android checkout.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -e android || -L android ]]; then
    echo 'android/ already exists. Use a clean checkout for the self-host build.' >&2
    exit 1
fi
work=$(mktemp -d .android-prepare.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
archive="$work/HomeMusic-source.zip"
curl --fail --location --silent --show-error --proto '=https' \
    https://github.com/justman-1/HomeMusic-public/releases/download/selfhost-v1.0.0/HomeMusic-source.zip -o "$archive"
echo "67e04ec565b8ff9dd88fa48d47a6a042cbcf2da1f5e33f2c5f97d484f4cb8cd7  $archive" | sha256sum --check
unzip -q "$archive" 'HomeMusic-public/android/*' -d "$work"
source_dir="$work/HomeMusic-public/android"
patch --batch --forward --fuzz=0 -d "$source_dir" -p1 < mobile/tempus.patch
mv -T --no-clobber "$source_dir" android
