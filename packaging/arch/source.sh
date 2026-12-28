#!/usr/bin/env bash
# Export one committed tree and generate a standalone, pinned PKGBUILD.
set -euo pipefail
if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo 'usage: bash packaging/arch/source.sh DESTINATION [COMMIT]' >&2
  exit 2
fi
if [[ $(git rev-parse --is-shallow-repository) != false ]]; then
  echo 'A full Git history is required to calculate the package revision.' >&2
  exit 1
fi
ref=HEAD
if [[ $# -eq 2 ]]; then ref=$2; fi
commit=$(git rev-parse --verify --end-of-options "$ref^{commit}")
short=$(printf '%s' "$commit" | cut -c1-12)
revision=$(git rev-list --count "$commit")
version=$(git show "$commit:Cargo.toml" | sed -n 's/^version = "\([0-9.]*\)"$/\1/p')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $commit =~ ^[0-9a-f]{40}$ ]]
directory=$1
mkdir -- "$directory"
archive="sky-harbor-$commit.tar"
git archive --format=tar --prefix=sky-harbor/ -o "$directory/$archive" "$commit"
test "$(git get-tar-commit-id < "$directory/$archive")" = "$commit"
checksum=$(sha256sum -- "$directory/$archive" | cut -d ' ' -f1)
git show "$commit:packaging/arch/PKGBUILD.in" |
  sed -e "s/@VERSION@/$version/g" -e "s/@REVISION@/$revision/g" \
      -e "s/@SHORT@/$short/g" -e "s/@COMMIT@/$commit/g" \
      -e "s/@SHA256@/$checksum/g" > "$directory/PKGBUILD"
git show -s --format=%ct "$commit" > "$directory/SOURCE_DATE_EPOCH"
(cd "$directory" && sha256sum -- "$archive" PKGBUILD SOURCE_DATE_EPOCH > SHA256SUMS)
printf 'source=%s revision=%s sha256=%s\n' "$commit" "$revision" "$checksum"
