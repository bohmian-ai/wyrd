#!/bin/bash
# Run wyrd-server directly as PID 1.
#
# `wyrd-server migrate` and `wyrd-server setup` run as one-off commands against
# the same image (`docker run ... wyrd-server migrate`), never from here.
set -Eeuo pipefail

# A fresh volume at /var/lib/wyrd (a Kubernetes PVC; only Docker copies the
# image's directories into a new named volume) lacks the local storage roots.
mkdir -p /var/lib/wyrd/storage /var/lib/wyrd/bifrost

exec /usr/local/bin/wyrd-server "$@"
