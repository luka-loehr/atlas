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
    precondition(index.confirmed("same", modified: existing, hashesOnServer: ["original"]))
    precondition(!index.confirmed("same", modified: nil, hashesOnServer: ["original"]))
    precondition(!index.confirmed("edited", modified: edited, hashesOnServer: ["before"]))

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
    precondition(!index.confirmed("edited", modified: edited, hashesOnServer: ["before"]))
    precondition(index.confirmed("edited", modified: edited, hashesOnServer: ["after"]))
    // Another edit while the server is confirming the last version.
    let later = Date(timeIntervalSince1970: 6)
    precondition(!index.confirmed("edited", modified: later, hashesOnServer: ["after"]))
}

try await checkBackupIndex()
print("Backup index tests passed")
