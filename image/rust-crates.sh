#!/usr/bin/env bash
# The Rust crates built into the image's two programs, struct-server and struct-supervisor, for
# linux/amd64 and linux/arm64. Struct's own crates (the path dependencies) are left out.
#
#   image/rust-crates.sh                 # the list: each crate's name, version and licence, as
#                                        # cargo reads them from the crates' own manifests
#   image/rust-crates.sh --texts         # every licence and notice file those crates ship, and
#                                        # those of the C libraries some of them build, from
#                                        # cargo's copies of the sources
#
# The list is committed as licenses/rust-crates.tsv, and the image's workflow fails when the list
# this script prints differs from it. The texts need the crates' sources, so the image's
# build makes them, after it compiles the programs, as /usr/share/struct/licenses/
# rust-crates-licences.txt.
set -euo pipefail

cd "$(dirname "$0")/.."

list() {
  printf 'crate\tversion\tlicence\n'
  for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    cargo tree --locked --offline --edges normal --target "$target" \
      --package struct-server --package struct-supervisor \
      --prefix none --format '{p}|{l}'
  done | sed -e 's/ (\*)$//' -e 's/ (proc-macro)//' | grep -v ' (/' \
    | awk -F'|' 'NF == 2 { split($1, name, " v"); printf "%s\t%s\t%s\n", name[1], name[2], $2 }' \
    | LC_ALL=C sort -u
}

# The crates that build a C library into the programs, with their versions: build dependencies
# such as openssl-src too, which the list above leaves out.
c_libraries() {
  for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
    cargo tree --locked --offline --edges normal,build --target "$target" \
      --package struct-server --package struct-supervisor --prefix none --format '{p}'
  done | awk '$1 ~ /^(rdkafka-sys|openssl-src|zstd-sys|libmimalloc-sys)$/ { printf "%s\t%s\n", $1, substr($2, 2) }' \
    | LC_ALL=C sort -u
}

# The licence and notice files at the top of a package, and in a LICENSES directory.
licence_files() {
  find "$1" -maxdepth 2 -type f \( -ipath "$1/LICEN[CS]E*" -o -ipath "$1/COPYING*" \
    -o -ipath "$1/NOTICE*" -o -ipath "$1/UNLICENSE*" -o -ipath "$1/COPYRIGHT*" \) | LC_ALL=C sort
}

texts() {
  local sources
  sources=$(find "${CARGO_HOME:-$HOME/.cargo}/registry/src" -mindepth 1 -maxdepth 1 -type d -print -quit)
  local rule
  rule=$(printf '=%.0s' {1..100})
  printf 'The licence and notice files of the Rust crates in struct-server and struct-supervisor, as\n'
  printf 'each crate ships them; rust-crates.tsv lists the crates. Then those of the C libraries some\n'
  printf 'of them build. A crate that ships no licence file names its licence, whose text is in this\n'
  printf 'directory (the Apache License 2.0 is opentelemetry-collector-contrib.LICENSE).\n'
  local name version licence package files
  list | while IFS=$'\t' read -r name version licence; do
    [ "$name" = crate ] && continue
    package="$sources/$name-$version"
    [ -d "$package" ] || { echo "rust-crates.sh: no source for $name $version in $sources" >&2; exit 1; }
    printf '\n%s\n%s %s: %s\n' "$rule" "$name" "$version" "$licence"
    files=$(licence_files "$package")
    if [ -z "$files" ]; then
      printf '\nThis package ships no licence file. Its licence is %s.\n' "$licence"
      continue
    fi
    while read -r file; do
      printf '\n--- %s\n\n' "${file#"$package"/}"
      cat "$file"
    done <<< "$files"
  done
  # librdkafka with the licences of the code it bundles, OpenSSL, zstd's BSD licence (zstd is
  # BSD or GPLv2; the crate takes the BSD one), and mimalloc's MIT licence.
  printf '\n%s\nThe C libraries those crates build from source\n' "$rule"
  local pattern
  c_libraries | while IFS=$'\t' read -r name version; do
    case "$name" in
      rdkafka-sys) pattern='librdkafka/LICENSE*' ;;
      openssl-src) pattern='openssl/LICENSE.txt' ;;
      zstd-sys) pattern='zstd/LICENSE' ;;
      libmimalloc-sys) pattern='c_src/mimalloc/v3/LICENSE' ;;
    esac
    package="$sources/$name-$version"
    files=$(compgen -G "$package/$pattern" | LC_ALL=C sort) \
      || { echo "rust-crates.sh: no C library licence in $name $version" >&2; exit 1; }
    while read -r file; do
      printf '\n--- %s\n\n' "${file#"$sources"/}"
      cat "$file"
    done <<< "$files"
  done
}

case "${1:-}" in
  "") list ;;
  --texts) texts ;;
  *) echo "usage: rust-crates.sh [--texts]" >&2; exit 2 ;;
esac
