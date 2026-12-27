#!/bin/bash
# Test backup and cleanup logic. No PhotoKit, server, or file changes.
set -euo pipefail
cd "$(dirname "$0")/.."
{
    cat Atlas/Core/Collections.swift
    sed -n '/^struct BackupIndex: /,/^}/p; /^struct OriginalVerification: /,/^}/p' Atlas/iOS/Photos/Model/BackupService.swift
    cat Tests/BackupTests.swift
} | xcrun swift -swift-version 5 "$@" -
