// Run with app/Tests/run-backup.sh on a Mac with Xcode.
import Foundation

private func checkBackupIndex() async throws {
    // Older versions wrote these fields using the nested Persisted type.
    let saved = Data(#"{"hashes":{"same":{"h":"original","m":1},"edited":{"h":"before","m":2},"gone":{"h":"deleted","m":3}},"onServer":["original","before"],"marker":20}"#.utf8)
    var index = try JSONDecoder().decode(BackupIndex.self, from: saved)
    let items = [
        BackupIndex.Item(id: "same", modified: 1, created: nil),
        BackupIndex.Item(id: "edited", modified: 4, created: nil),
        BackupIndex.Item(id: "new", modified: 5, created: nil),
    ]

    // Keep an unchanged hash. A missing resource or failed read after an
    // edit must never leave the old confirmed hash in the cleanup list.
    let pending = index.begin(items)
    precondition(pending.map(\.id) == ["edited", "new"])
    precondition(index.hashes["gone"] == nil && index.hashes["edited"] == nil)
    precondition(!index.complete(items.count))
    let existing = Date(timeIntervalSince1970: 1)
    let edited = Date(timeIntervalSince1970: 4)
    func candidate(_ id: String, _ modified: Date?, _ created: Date? = nil, _ cutoff: Date? = nil,
                   eligible: Bool = true) -> String? {
        index.cleanupHash(id, modified: modified, created: created, olderThan: cutoff, eligible: eligible)
    }
    precondition(candidate("same", existing) == "original")
    precondition(candidate("same", nil) == nil)
    precondition(candidate("edited", edited) == nil)
    precondition(candidate("same", existing, nil, edited) == nil)
    precondition(candidate("same", existing, edited, edited) == nil)
    precondition(candidate("same", existing, edited, existing) == nil)
    precondition(candidate("same", existing, existing, edited) == "original")
    precondition(candidate("same", existing, existing, edited, eligible: false) == nil)

    // One readable original, one unreadable. Retry only the missing one.
    index.hashes["new"] = .init(h: "fresh", m: 5)
    let partial = try JSONEncoder().encode(index)
    index = try JSONDecoder().decode(BackupIndex.self, from: partial)
    precondition(index.marker == Date(timeIntervalSinceReferenceDate: 20))
    precondition(index.onServer == ["original", "before"])
    precondition(index.begin(items).map(\.id) == ["edited"])
    precondition(!index.complete(items.count))

    index.hashes["edited"] = .init(h: "after", m: 4)
    precondition(index.begin(items).isEmpty)
    precondition(index.complete(items.count))
    let interrupted = Task { [index] in
        withUnsafeCurrentTask { $0?.cancel() }
        return index.complete(items.count)
    }
    let published = await interrupted.value
    precondition(!published)
    precondition(candidate("edited", edited) == nil)
    index.onServer.insert("after")
    precondition(candidate("edited", edited) == "after")
    // Another edit while the server is confirming the last version.
    let later = Date(timeIntervalSince1970: 6)
    precondition(candidate("edited", later) == nil)
}

private func checkVerification() async throws {
    let ids = ["one": "a", "two": "b", "another": "a"]
    let kept = try await OriginalVerification.verify(ids) { body in
        let request = try JSONSerialization.jsonObject(with: JSONEncoder().encode(body)) as! [String: Any]
        precondition(request["verify_originals"] as? Bool == true)
        precondition((request["hashes"] as! [String]).sorted() == ["a", "b"])
        return Data(#"{"have":["a","unrequested"],"verified_originals":true}"#.utf8)
    }
    precondition(kept == ["one": "a", "another": "a"])
    let none = try await OriginalVerification.verify(ids) { _ in
        Data(#"{"have":[],"verified_originals":true}"#.utf8)
    }
    precondition(none.isEmpty)

    for invalid in [#"{"have":["a","b"]}"#, #"{"have":["a"],"verified_originals":false}"#,
                    #"{"have":["b"],"verified_originals":"true"}"#, #"{"verified_originals":true}"#, "{"] {
        do {
            _ = try await OriginalVerification.verify(ids) { _ in Data(invalid.utf8) }
            preconditionFailure("Accepted an unverified response")
        } catch { }
    }

    let many = Dictionary(uniqueKeysWithValues: (1...17).map { ("asset\($0)", "hash\($0)") })
    var sizes: [Int] = []
    let all = try await OriginalVerification.verify(many) { body in
        sizes.append(body.hashes.count)
        return try JSONSerialization.data(withJSONObject: ["have": body.hashes, "verified_originals": true])
    }
    precondition(sizes == [8, 8, 1] && all == many)
    var calls = 0
    do {
        _ = try await OriginalVerification.verify(many) { body in
            calls += 1
            if calls == 2 { throw URLError(.timedOut) }
            return try JSONSerialization.data(withJSONObject: ["have": body.hashes, "verified_originals": true])
        }
        preconditionFailure("Allowed a partial response after a timeout")
    } catch { precondition(calls == 2) }

    let interrupted = Task {
        try await OriginalVerification.verify(ids) { _ in
            withUnsafeCurrentTask { $0?.cancel() }
            return Data(#"{"have":["a","b"],"verified_originals":true}"#.utf8)
        }
    }
    do {
        _ = try await interrupted.value
        preconditionFailure("Allowed cancelled verification")
    } catch is CancellationError { }
}

try await checkBackupIndex()
try await checkVerification()
print("Backup index and original verification tests passed")
