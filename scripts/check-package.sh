#!/bin/sh
# Checks that a built package can load plugins: the window finds the program
# that does in its own folder (ADR 41), that program starts, and the plugin of
# the tests is not shipped.
#
# usage: check-package.sh PACKAGE
set -eu

package=${1:?the package is needed, such as the output of nix build}
fail() {
  echo "check-package: $1" >&2
  exit 1
}

for program in pathos pathos-plugin-host; do
  [ -x "$package/bin/$program" ] || fail "$package/bin has no $program; see cargoBuildFlags in flake.nix"
done
# A wrapper starts the window from another file, whose folder counts then.
if [ -e "$package/bin/.pathos-wrapped" ]; then
  [ "$(dirname "$(readlink -f "$package/bin/.pathos-wrapped")")" = "$(dirname "$(readlink -f "$package/bin/pathos-plugin-host")")" ] ||
    fail "the window and the program that loads plugins are in different folders"
fi

if said=$("$package/bin/pathos-plugin-host" 2>&1); then
  fail "pathos-plugin-host runs alone"
fi
case $said in
*"it is of no use alone"*) ;;
*) fail "pathos-plugin-host does not start: $said" ;;
esac

found=$(find "$package/" -name '*pathos*test*plugin*')
[ -z "$found" ] || fail "the plugin of the tests is shipped: $found"
