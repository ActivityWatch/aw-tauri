#!/usr/bin/env bash
# Install apt packages in CI without letting one bad mirror cost the whole job.
# Each network phase gets its own limit and the whole thing is tried up to
# three times. The install itself runs from the local cache, offline, and is
# never interrupted by a timeout (a killed dpkg leaves a half-configured system).
set -uo pipefail

opts=(-o Acquire::Retries=3 -o Acquire::http::Timeout=30 -o Acquire::https::Timeout=30 -o DPkg::Lock::Timeout=60)

for attempt in 1 2 3; do
  if sudo timeout 120 apt-get update "${opts[@]}" &&
    sudo timeout 120 apt-get install -y --download-only "${opts[@]}" "$@"; then
    sudo apt-get install -y "${opts[@]}" "$@"
    exit $?
  fi
  echo "apt attempt $attempt/3 failed or timed out" >&2
  sleep 5
done
echo "apt gave up after 3 attempts" >&2
exit 1
