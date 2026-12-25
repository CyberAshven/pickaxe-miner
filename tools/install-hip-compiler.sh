#!/usr/bin/env bash
# Install the pinned ROCm HIP compiler on an Ubuntu 24.04 (noble) x86_64
# runner: the one place for the versions CI and the release build with.
set -euo pipefail

# The ubuntu-24.04 runner image lists packages.microsoft.com, which 403s and
# is unsigned. Nothing here is installed from it.
if [ -f /etc/apt/sources.list ]; then sudo sed -i '/packages\.microsoft\.com/d' /etc/apt/sources.list; fi
grep -l packages.microsoft.com /etc/apt/sources.list.d/* 2>/dev/null | xargs -r sudo rm -f || true
sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends ca-certificates curl gpg python3
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://repo.radeon.com/rocm/rocm.gpg.key |
  gpg --batch --yes --dearmor |
  sudo tee /etc/apt/keyrings/rocm.gpg >/dev/null
echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/rocm.gpg] https://repo.radeon.com/rocm/apt/7.0.2 noble main' |
  sudo tee /etc/apt/sources.list.d/rocm.list >/dev/null
sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends \
  libxml2 \
  rocm-llvm=20.0.0.25385.70002-56~24.04 \
  rocm-device-libs=1.0.0.70002-56~24.04 \
  hip-dev=7.0.51831.70002-56~24.04 \
  hipcc=1.1.1.70002-56~24.04
