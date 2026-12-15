#!/bin/sh
set -eu
umask 077
exec python3 -IB "$(dirname "$0")/cutting_edge.py"
