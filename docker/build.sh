#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TAG="${1:-latest}"

docker build -f "$ROOT/docker/Dockerfile" -t "rcode:$TAG" "$ROOT"
