#!/usr/bin/env bash
# Tests check-package.sh with packages of scripts.
set -euo pipefail

check=$(cd "$(dirname "$0")" && pwd)/check-package.sh
packages=$(mktemp -d)
trap 'rm -rf "$packages"' EXIT
failures=0

# package NAME: makes a package that passes, and prints its path.
package() {
  local package=$packages/$1
  mkdir -p "$package/bin"
  printf '#!/bin/sh\n' >"$package/bin/pathos"
  cp "$package/bin/pathos" "$package/bin/.pathos-wrapped"
  printf '#!/bin/sh\necho "pathos starts this program; it is of no use alone" >&2\nexit 1\n' \
    >"$package/bin/pathos-plugin-host"
  chmod +x "$package"/bin/*
  echo "$package"
}

# expect WANT(pass|fail) DESCRIPTION PACKAGE
expect() {
  local status=0
  "$check" "$3" >/dev/null 2>&1 || status=$?
  if { [ "$1" = pass ] && [ "$status" -ne 0 ]; } || { [ "$1" = fail ] && [ "$status" -ne 1 ]; }; then
    echo "FAIL: $2 (exit $status)"
    failures=1
  fi
}

good=$(package good)
expect pass "a package with both programs" "$good"
ln -s "$good" "$packages/link"
expect pass "a link to it, such as ./result" "$packages/link"
plain=$(package plain)
rm "$plain/bin/.pathos-wrapped"
expect pass "a package without a wrapper" "$plain"

for program in pathos pathos-plugin-host; do
  missing=$(package "without-$program")
  rm "$missing/bin/$program"
  expect fail "a package without $program" "$missing"
done
apart=$(package apart)
mkdir "$apart/libexec"
mv "$apart/bin/.pathos-wrapped" "$apart/libexec/pathos"
ln -s ../libexec/pathos "$apart/bin/.pathos-wrapped"
expect fail "a window in another folder" "$apart"
broken=$(package broken)
printf '#!/bin/sh\necho "a library is missing" >&2\nexit 127\n' >"$broken/bin/pathos-plugin-host"
expect fail "a host that does not start" "$broken"
alone=$(package alone)
printf '#!/bin/sh\necho "it is of no use alone"\n' >"$alone/bin/pathos-plugin-host"
expect fail "a host that runs alone" "$alone"
for shipped in lib/libpathos_test_plugin.so lib/libpathos_test_plugin.dylib lib/pathos-test-plugin.clap; do
  with=$(package "with-$(basename "$shipped")")
  mkdir -p "$with/lib"
  : >"$with/$shipped"
  expect fail "a package with $shipped" "$with"
done
ln -s "$with" "$packages/link-with"
expect fail "a link to a package with the plugin of the tests" "$packages/link-with"

exit "$failures"
