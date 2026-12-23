#!/usr/bin/env bash
# Reclaims the space Docker experiments leave behind.
#
# The WSL/Docker VHDX only shrinks after the data is gone, and that last step
# is done from Windows: `wsl --shutdown`, then compact the disk image
# (Docker Desktop: Settings > Resources > Advanced; or Optimize-VHD / diskpart).
set -euo pipefail

docker container prune -f
docker builder prune -af
docker image prune -f
docker system df
