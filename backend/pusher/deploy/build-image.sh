#!/usr/bin/env bash
# Build the pusher image from only the files it needs (deploy/Dockerfile).
#   backend/pusher/deploy/build-image.sh [tag]   (default oil-perps-pusher)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$ROOT"
tar -c \
  backend/pusher/deploy/Dockerfile \
  frontend/package.json frontend/src/config/pythFeeds.ts frontend/src/utils/oracleAccount.ts frontend/src/utils/session.ts \
  backend/pusher/package.json backend/pusher/package-lock.json backend/pusher/tsconfig.json backend/pusher/src \
  | docker build -f backend/pusher/deploy/Dockerfile -t "${1:-oil-perps-pusher}" -
