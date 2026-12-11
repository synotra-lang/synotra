#!/usr/bin/env bash
set -eu
if (( $# < 1 )); then
    echo "Usage: $0 FILE.sy [VM options]" >&2
    exit 2
fi
root=$(cd -- "$(dirname -- "$0")" && pwd)
source_file=$1
shift
"$root/target/release/synotra" "$source_file"
exec "$root/target/release/syvm" "${source_file%.*}.syi" "$@"
