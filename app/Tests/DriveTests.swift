// Run with app/Tests/run-drive.sh on a Mac with Xcode.
import Foundation

private enum FixtureError: Error { case offline }

private final class DemoMoveFixture {
    let lock = NSLock()
    var driveFiles: [(id: Int, folderID: Int?)] = [(1, nil)]
    var driveFolders: [(id: Int, parentID: Int?)] = [(1, nil), (2, 1), (3, 2), (4, nil)]

    func checkMoves() throws {
        func reject(_ folders: [Int], to target: Int) {
            let before = driveFolders.map(\.parentID)
            do {
                try driveMove(files: [1], folders: folders, to: target)
                preconditionFailure("Accepted an invalid demo destination")
            } catch {
                precondition(driveFiles[0].folderID == nil)
                precondition(driveFolders.map(\.parentID) == before)
            }
        }

        reject([1], to: 1) // self
        reject([1], to: 2) // immediate child
        reject([4, 1], to: 3) // grandchild, with another folder and a file
        reject([], to: 99) // destination removed since the picker opened
        driveFolders[0].parentID = 3
        reject([4], to: 2) // a pre-existing loop
        driveFolders[0].parentID = nil

        try driveMove(files: [1], folders: [4], to: 3)
        precondition(driveFiles[0].folderID == 3 && driveFolders[3].parentID == 3)
        try driveMove(files: [1], folders: [4], to: nil)
        precondition(driveFiles[0].folderID == nil && driveFolders[3].parentID == nil)
    }
}

/// A suspended load lets us choose the completion order without sleep timers.
@MainActor private final class Gate {
    private var resume: CheckedContinuation<String, Never>?

    func wait() async -> String {
        await withCheckedContinuation { resume = $0 }
    }

    func finish(_ value: String) async {
        while resume == nil { await Task.yield() }
        resume?.resume(returning: value)
        resume = nil
    }
}

@MainActor private func checkLoading() async {
    let source = DriveLoad<String>()
    let gate = Gate()
    let old = Task { await source.load { await gate.wait() } }
    while !source.loading { await Task.yield() }
    await source.load(reset: true) { "new" }
    await gate.finish("old")
    let published = await old.value
    precondition(!published && source.value == "new")
    await source.load { throw FixtureError.offline }
    precondition(source.failed && source.value == "new")
    await source.load(reset: true) { throw FixtureError.offline }
    precondition(source.failed && source.value == nil)
    await source.load { "recovered" }
    precondition(!source.failed && !source.loading && source.value == "recovered")

    let cancelled = Task { await source.load { await gate.wait() } }
    while !source.loading { await Task.yield() }
    cancelled.cancel()
    await gate.finish("cancelled")
    _ = await cancelled.value
    precondition(!source.failed && !source.loading && source.value == "recovered")

    let refresh = Task { await source.load { await gate.wait() } }
    while !source.loading { await Task.yield() }
    source.update { $0 = "edited" }
    await gate.finish("snapshot before edit")
    _ = await refresh.value
    precondition(source.value == "edited" && !source.loading)
    source.clear()
    precondition(source.value == nil && !source.loading && !source.failed)
}

@MainActor private func checkTable() async throws {
    // Search omits folder totals and the breadcrumb array.
    let response = Data(#"{"folders":[{"id":1,"name":"Z"}],"files":[{"id":1,"name":"File 10","size":10,"hash":"a"},{"id":2,"name":"File 2","size":20,"hash":"b"}]}"#.utf8)
    let listing = try JSONDecoder().decode(DriveListing.self, from: response)
    precondition(listing.path.isEmpty && listing.folders[0].items == 0)
    var table = DriveTableData(foldersFirst: true)
    let source = DriveLoad<DriveListing>()
    guard let prepared = await source.loadTable(foldersFirst: true, sort: table.sort, { listing }) else {
        preconditionFailure("Missing prepared rows")
    }
    table.install(prepared)
    precondition(table.rows.map(\.id) == ["d1", "f2", "f1"])
    precondition(table.selected(["f1", "f2"]).map(\.id) == ["f2", "f1"])
    precondition(DriveTableData.canDelete(table.selected(["d1"])))
    precondition(DriveTableData.canDelete(table.selected(["f1", "f2"])))
    precondition(!DriveTableData.canDelete(table.selected(["d1", "f1"])))
    precondition(!DriveTableData.canDelete(table.selected([])))
    table.sort = [KeyPathComparator(\DriveRow.size, order: .forward)]
    table.install(prepared) // late response prepared under the earlier ordering
    precondition(table.rows.map(\.id) == ["d1", "f1", "f2"])
    var results = DriveTableData(foldersFirst: false)
    results.setListing(listing)
    precondition(results.rows.map(\.id) == ["f2", "f1", "d1"])

    let files = (0..<10_000).map { id in
        DriveFile(id: id, name: "File \(id)", hash: "test", size: Int64(id), mime: nil, modifiedAt: nil)
    }
    table.setListing(DriveListing(files: files))
    let ids: Set<String> = ["f9999", "f20", "f10", "missing"]
    for _ in 0..<100 {
        precondition(table.selected(ids).map(\.id) == ["f10", "f20", "f9999"])
    }
    table.setListing(DriveListing())
    precondition(table.selected(ids).isEmpty)
}

private func checkExports() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
    defer { try? FileManager.default.removeItem(at: dir) }
    let source = dir.appendingPathComponent("source")
    try Data("original".utf8).write(to: source)
    let first = try DriveExport.copy(source, named: "file.tar.gz", into: dir)
    try Data("new".utf8).write(to: source)
    let second = try DriveExport.copy(source, named: "file.tar.gz", into: dir)
    let third = try DriveExport.copy(source, named: "source", into: dir)
    precondition(first.lastPathComponent == "file.tar.gz")
    precondition(second.lastPathComponent == "file.tar 2.gz")
    precondition(third.lastPathComponent == "source 2")
    let contents = try [first, second, third].map { try String(contentsOf: $0, encoding: .utf8) }
    precondition(contents == ["original", "new", "new"])
}

await checkLoading()
try await checkTable()
try DemoMoveFixture().checkMoves()
try checkExports()
print("Files tests passed")
