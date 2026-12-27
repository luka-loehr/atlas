#!/bin/bash
# Test only the persisted backup index. No PhotoKit, server, or file changes.
set -euo pipefail
cd "$(dirname "$0")/.."
{
    sed -n '/^struct BackupIndex: /,/^}/p' Atlas/iOS/Photos/Model/BackupService.swift
    cat Tests/BackupTests.swift
} | xcrun swift -swift-version 5 "$@" -
