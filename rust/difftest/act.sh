#!/bin/sh
# SPDX-License-Identifier: CECILL-C
# Copyright (C) 2026 Jonathan Mills
#
# A policy action for the side-by-side tests of stage 6d
# (scan-cases/stage6d-actions.toml): its arguments on stderr (a run logs
# them), the first one on stdout (the checker status manager keeps it);
# it fails (exit status 3) when an argument contains "FAIL". It changes
# nothing.
echo "act: $*" >&2
echo "$1"
case "$*" in
*FAIL*) exit 3 ;;
esac
exit 0
