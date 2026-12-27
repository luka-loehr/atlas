import AppKit
import UniformTypeIdentifiers

/// A row of a Files table: a folder or a file.
struct DriveRow: Identifiable, Hashable {
    enum Item: Hashable { case folder(DriveFolder), file(DriveFile) }
    let item: Item

    var id: String {
        switch item {
        case .folder(let f): "d\(f.id)"
        case .file(let f): "f\(f.id)"
        }
    }
    var name: String {
        switch item {
        case .folder(let f): f.name
        case .file(let f): f.name
        }
    }
    var size: Int64 {
        switch item {
        case .folder(let f): f.bytes
        case .file(let f): f.size
        }
    }
    var modified: Date {
        if case .file(let f) = item { return f.modifiedAt ?? .distantPast }
        return .distantPast
    }
    var isFolder: Bool { if case .folder = item { true } else { false } }
    var file: DriveFile? { if case .file(let f) = item { f } else { nil } }
    var folder: DriveFolder? { if case .folder(let f) = item { f } else { nil } }

    var type: UTType {
        isFolder ? .folder : UTType(filenameExtension: (name as NSString).pathExtension) ?? .data
    }
    /// What the Finder calls it: "PDF document", "Folder".
    var kind: String {
        let text = type.localizedDescription ?? "Document"
        return text.prefix(1).uppercased() + text.dropFirst()
    }
    /// The Finder's own icon for the type.
    var icon: NSImage { NSWorkspace.shared.icon(for: type) }

    static func rows(_ listing: DriveListing) -> [DriveRow] {
        listing.folders.map { DriveRow(item: .folder($0)) } + listing.files.map { DriveRow(item: .file($0)) }
    }
}

/// Keep the prepared rows until the listing or sort order actually changes.
/// A selection, toolbar update or context menu must not re-sort the directory.
struct DriveTableData: Sendable {
    let foldersFirst: Bool
    var sort = [KeyPathComparator(\DriveRow.name, comparator: .localizedStandard)] {
        didSet { if sort != oldValue { prepare() } }
    }
    private(set) var rows: [DriveRow] = []
    private var positions: [String: Int] = [:]
    private var listing = DriveListing()

    init(foldersFirst: Bool) { self.foldersFirst = foldersFirst }

    mutating func setListing(_ listing: DriveListing) {
        self.listing = listing
        prepare()
    }

    /// If the sort changed during a refresh, keep the user's latest choice.
    mutating func install(_ fresh: Self) {
        if fresh.sort == sort { self = fresh } else { setListing(fresh.listing) }
    }

    private mutating func prepare() {
        if foldersFirst {
            let folders = listing.folders.map { DriveRow(item: .folder($0)) }.sorted(using: sort)
            let files = listing.files.map { DriveRow(item: .file($0)) }.sorted(using: sort)
            rows = folders + files
        } else {
            rows = DriveRow.rows(listing).sorted(using: sort)
        }
        positions.removeAll(keepingCapacity: true)
        positions.reserveCapacity(rows.count)
        for (i, row) in rows.enumerated() { positions[row.id] = i }
    }

    func selected(_ ids: Set<String>) -> [DriveRow] {
        if ids.isEmpty { return [] }
        if ids.count > rows.count / 4 { return rows.filter { ids.contains($0.id) } }
        return ids.compactMap { positions[$0] }.sorted().map { rows[$0] }
    }

    /// Files can be restored. Deleting a folder is permanent and requires a
    /// separate, single-folder confirmation. Never trash part of a selection.
    static func canDelete(_ selection: [DriveRow]) -> Bool {
        selection.count == 1 || (!selection.isEmpty && selection.allSatisfy { !$0.isFolder })
    }
}

extension DriveLoad where Value == DriveListing {
    /// Initial sorting can take several frames for a large folder. Prepare
    /// the rows off the main actor before publishing the response.
    func loadTable(foldersFirst: Bool, sort: [KeyPathComparator<DriveRow>],
                   _ fetch: () async throws -> DriveListing) async -> DriveTableData? {
        var table: DriveTableData?
        let published = await load {
            let listing = try await fetch()
            try Task.checkCancellation()
            table = await Task.detached(priority: .userInitiated) {
                var data = DriveTableData(foldersFirst: foldersFirst)
                data.sort = sort
                data.setListing(listing)
                return data
            }.value
            return listing
        }
        return published ? table : nil
    }
}
