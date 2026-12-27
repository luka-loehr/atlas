#!/bin/bash
# Exercise the Files models directly. No UI, network, server, or signing required.
set -euo pipefail
cd "$(dirname "$0")/.."
{
    # Requests use the app's auth and demo services. Stop at that boundary.
    sed '/^struct DriveClient: /,$d' Atlas/Photos/Model/DriveClient.swift
    sed '/^@MainActor /,$d' Mac/Files/DriveTransfer.swift
    # Exercise the demo mutation against a small in-memory folder tree.
    echo 'private extension DemoMoveFixture {'
    sed -n '/^    func driveMove(/,/^    }$/p' Atlas/Core/DemoMode.swift
    echo '}'
    cat Mac/Files/DriveRow.swift Tests/DriveTests.swift
} | xcrun swift -swift-version 5 "$@" -
