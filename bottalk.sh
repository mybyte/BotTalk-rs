#!/bin/sh
set -eu

# The binary loads .env from the working directory. Exported variables win.
cd "$(dirname "$0")"
if [ "$#" -eq 0 ]; then
    set -- serve
fi
exec "${BOTTALK_BIN:-bottalk}" "$@"
