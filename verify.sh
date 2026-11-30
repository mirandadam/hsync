#!/bin/bash
# Demonstrates hsync end to end in a temporary directory, removed on exit.
set -euo pipefail
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/source" "$dir/dest"
echo "Hello World" > "$dir/source/file1.txt"
dd if=/dev/urandom of="$dir/source/large_file.bin" bs=1M count=10 status=none

cargo run --quiet -- --source "$dir/source" --dest "$dir/dest" --bwlimit 10M \
    --db "$dir/hsync.db" --log "$dir/hsync.log"

cmp "$dir/source/file1.txt" "$dir/dest/file1.txt"
cmp "$dir/source/large_file.bin" "$dir/dest/large_file.bin"
test -s "$dir/hsync.db"
grep -q "SUMMARY .* exit=0" "$dir/hsync.log"
echo "Verification passed"
