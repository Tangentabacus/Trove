#!/bin/sh
# For the checks: waits until the container "trove" is well and has asked for setup, then stops it cleanly.
set -eu
for i in $(seq 90); do [ "$(docker inspect -f '{{.State.Health.Status}}' trove)" = healthy ] && break; sleep 1; done
docker logs trove
test "$(docker inspect -f '{{.State.Health.Status}}' trove)" = healthy
docker logs trove 2>&1 | grep -q "Setup code:"
curl -ksf https://localhost:8443/api/v1/health
docker exec trove /trove-away version
docker stop trove
test "$(docker inspect -f '{{.State.ExitCode}}' trove)" = 0
