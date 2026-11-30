#!/bin/sh
# Starts the host for tests/cancel.rs with its standard error in a file, or
# hangs if there is no host to start.
exec 2>"$PATHOS_ERRORS"
if [ -n "$PATHOS_HOST" ]; then
  exec "$PATHOS_HOST" "$@"
fi
sleep 600 &
echo "$PATHOS_HANGS" >&2
wait
