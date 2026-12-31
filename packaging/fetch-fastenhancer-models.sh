#!/bin/sh
# Download the experimental FastEnhancer Base weights and verify them.
# No runtime or model downloads happen in litzd itself.
# Usage: packaging/fetch-fastenhancer-models.sh DIR
set -eu
dir=${1:?usage: fetch-fastenhancer-models.sh DIR}
rev=cdbef813926596e422b1e3854feed01396ab6dd7
hash=1875884b9643d5e41024cd108cf180a6223e7a499d3252f03fd9afa9d8ea703d
mkdir -p "$dir"
file="$dir/base.onnx"
if [ ! -f "$file" ]; then
  curl -fsSL --retry 3 -o "$file.part" \
    "https://raw.githubusercontent.com/RemakeLive/nnnoiseless-apps/$rev/web/public/models/base.onnx"
  echo "$hash  $file.part" | sha256sum -c -
  mv "$file.part" "$file"
fi
echo "$hash  $file" | sha256sum -c -
