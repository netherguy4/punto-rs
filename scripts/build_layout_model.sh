#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

cd "$work"
dnf download --quiet hunspell-ru hunspell-devel.x86_64
for package in ./*.rpm; do
    rpm2cpio "$package" | cpio --quiet -idm
done
./usr/bin/unmunch usr/share/hunspell/ru_RU.dic usr/share/hunspell/ru_RU.aff 2>/dev/null |
    iconv -f koi8-r -t utf-8 > ru_words.txt
grep -E '^[a-z]+$' /usr/share/dict/words > en_words.txt

cd "$root"
cargo run --quiet --locked --release --example train_layout_model -- \
    "$work/en_words.txt" "$work/ru_words.txt" src/layout
