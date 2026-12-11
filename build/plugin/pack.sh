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
# Modes are set in the archive itself: chmod does not stick on a Windows file system.
t="--owner=0 --group=0 --numeric-owner"
(cd "$stage" && tar $t --mode=644 -cf files.tar manifest.json && tar $t --mode=755 -rf files.tar bin)
gzip -9 -n -c "$stage/files.tar" > "$out/harmony-matter.tar.gz"
ls -l "$out/harmony-matter.tar.gz"
