#!/bin/sh
# Optional FastEnhancer weights. No runtime or model downloads in litzd.
set -eu
dir=${1:?usage: fetch-fastenhancer-models.sh DIR}
rev=cdbef813926596e422b1e3854feed01396ab6dd7
mkdir -p "$dir"
fetch() {
    name=$1
    hash=$2
    file="$dir/$name.onnx"
    if [ ! -f "$file" ]; then
        curl -fsSL --retry 3 -o "$file.part" "https://raw.githubusercontent.com/RemakeLive/nnnoiseless-apps/$rev/web/public/models/$name.onnx"
        echo "$hash  $file.part" | sha256sum -c -
        mv "$file.part" "$file"
    fi
    echo "$hash  $file" | sha256sum -c -
}
fetch nano e1cbd1ee493dd5ee3a2168925b197769d8a287cc5bfd403a1961bf92769af81e
fetch base 1875884b9643d5e41024cd108cf180a6223e7a499d3252f03fd9afa9d8ea703d
fetch mini 02986810bd4ecfa0b1faf3d69cf874739068ab8579f6e8ebf0671cd102f0bf86
