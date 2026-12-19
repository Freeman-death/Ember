#!/bin/sh
# Ember daemon container entrypoint (T01 slice 4).
#
# `exec` (not a bare call) keeps PID 1 as the daemon, so `docker stop` /
# Kubernetes SIGTERM reaches the signal handler that drains in-flight
# work (EMBER_DAEMON_DRAIN_SECS, default 30 s) and exits 0. Run one
# container per data dir: the flock on <data-dir>/ember.lock refuses a
# second instance rather than corrupting queue state.
set -eu

export EMBER_DATA_DIR="${EMBER_DATA_DIR:-/data}"
mkdir -p "$EMBER_DATA_DIR/logs"

echo "ember-daemon-entrypoint: data dir $EMBER_DATA_DIR" >&2
exec ember daemon --foreground
