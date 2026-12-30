#!/bin/sh
set -eu
printf '%s\n' "$2"
ls -ld "$(dirname "$2")"
exec "$(dirname "$0")/capture" "$@"
