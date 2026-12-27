#!/bin/bash
# Exercise real cache code in a temporary directory, offline.
set -euo pipefail
cd "$(dirname "$0")/.."
cat Atlas/Core/Platform.swift Atlas/Photos/Model/Cache/{MediaStore,GridTiles}.swift Tests/CacheTests.swift |
    xcrun swift -swift-version 5 "$@" -
