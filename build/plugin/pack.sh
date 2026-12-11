#!/bin/sh
# Makes harmony-matter.tar.gz, the Harmony-NG plugin archive, from the MIPS build.
#   sh build/plugin/pack.sh <path to the MIPS harmony-matter binary> [out dir]
set -eu
bin=$1; out=${2:-.}
here=$(cd "$(dirname "$0")" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin"
cp "$here/manifest.json" "$stage/"
tr -d '\r' < "$here/bin/run" > "$stage/bin/run"
cp "$bin" "$stage/bin/harmony-matter"
chmod 755 "$stage/bin/run" "$stage/bin/harmony-matter"
(cd "$stage" && tar --owner=0 --group=0 --numeric-owner -czf - manifest.json bin) > "$out/harmony-matter.tar.gz"
ls -l "$out/harmony-matter.tar.gz"
