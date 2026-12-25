import SwiftUI

/// File browser view: folder tree and content-addressed files from the Atlas
/// server. Root includes search and trash; every level supports upload, create,
/// rename, move, and delete.
struct DriveScreen: View {
    var library: Library
    /// The search tab opened from Files: the root becomes a file search.
    var searchMode = false

    var body: some View {
        NavigationStack {
            DriveFolderScreen(client: DriveClient(host: library.host), isRoot: true, searchMode: searchMode)
                .navigationDestination(for: DriveFolder.self) { f in
                    DriveFolderScreen(client: DriveClient(host: library.host),
                                      folder: f.id, title: f.name)
                }
                .navigationDestination(for: DriveCrumb.self) { c in
                    DriveFolderScreen(client: DriveClient(host: library.host),
                                      folder: c.id, title: c.name)
                }
                .navigationDestination(for: DriveTrashRoute.self) { _ in
                    DriveTrashScreen(client: DriveClient(host: library.host))
                }
        }
    }
}

struct DriveTrashRoute: Hashable {}

/// Target of a move action (file or folder) for the move picker sheet.
enum DriveMoveTarget: Identifiable {
    case file(DriveFile)
    case folder(DriveFolder)
    var id: String {
        switch self {
        case .file(let f): return "f\(f.id)"
        case .folder(let d): return "d\(d.id)"
        }
    }
}
