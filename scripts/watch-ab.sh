#!/bin/sh
# Arguments must be absolute paths to the two watch_ab binaries.
set -eu
scratch=$(mktemp -d)
cd "$scratch"
mkdir -p fixture/a/b
for i in $(seq 1 20)
do
    "$1" flat
    rm fixture/a/b/file
    "$2" recursive
    rm fixture/a/b/file
done
