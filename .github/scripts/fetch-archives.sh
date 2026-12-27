#!/usr/bin/env bash
# Downloads the archives the build and the tests need, checks their pinned SHA-256
# and unpacks them where build.rs and the tests look for them.
#
# Usage: fetch-archives.sh <vosk-lib|vosk-models|chrome>...
#
# Archives are kept in ~/.cache/dilo-ci, which the workflow caches. The checksum is
# verified on every run, also for archives restored from the cache.
set -euo pipefail

cache="$HOME/.cache/dilo-ci"
share="$HOME/.local/share/dilo"
chrome_version=159.0.8154.112

fetch() {
  local url=$1 sha256=$2 destination=$3 file
  file="$cache/$sha256.zip"
  if [[ ! -f $file ]]; then
    echo "Downloading $url"
    curl -fsSL --retry 5 --retry-all-errors --connect-timeout 20 -o "$file.part" "$url"
    mv "$file.part" "$file"
  else
    echo "Using the cached copy of $url"
  fi
  echo "$sha256  $file" | sha256sum --check --strict -
  mkdir -p "$destination"
  unzip -q -o "$file" -d "$destination"
}

mkdir -p "$cache"
for name in "$@"; do
  case $name in
    vosk-lib)
      fetch https://github.com/alphacep/vosk-api/releases/download/v0.3.45/vosk-linux-x86_64-0.3.45.zip \
        bbdc8ed85c43979f6443142889770ea95cbfbc56cffb5c5dcd73afa875c5fbb2 \
        "$share/vosk-linux-x86_64-0.3.45"
      test -f "$share/vosk-linux-x86_64-0.3.45/vosk-linux-x86_64-0.3.45/libvosk.so"
      ;;
    vosk-models)
      fetch https://alphacephei.com/vosk/models/vosk-model-small-es-0.42.zip \
        09b239888f633ef2f0b4e09736e3d9936acfd810bc65d53fad45261762c6511f \
        "$share/vosk-model-small-es-0.42"
      fetch https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip \
        30f26242c4eb449f948e42cb302dd7a686cb29a3423a8367f99ff41780942498 \
        "$share/vosk-model-small-en-us-0.15"
      test -d "$share/vosk-model-small-es-0.42/vosk-model-small-es-0.42"
      test -d "$share/vosk-model-small-en-us-0.15/vosk-model-small-en-us-0.15"
      ;;
    chrome)
      fetch "https://storage.googleapis.com/chrome-for-testing-public/$chrome_version/linux64/chrome-linux64.zip" \
        6b10f4a9d82f26bff4c2ad4884f3ff955245de7cd8c9ec0745eee485fdd2f4eb \
        "$share/chrome-for-testing"
      test -x "$share/chrome-for-testing/chrome-linux64/chrome"
      ;;
    *)
      echo "unknown archive: $name" >&2
      exit 2
      ;;
  esac
done
