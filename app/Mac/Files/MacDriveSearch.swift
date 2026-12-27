import SwiftUI
import QuickLook

/// Files search: names and the contents of documents.
struct MacDriveSearch: View {
    let query: String
    @Environment(AppModel.self) private var model
    @Environment(MacWindowState.self) private var window
    @State private var results = DriveLoad<DriveListing>()
    @State private var selection: Set<String> = []
    @State private var table = DriveTableData(foldersFirst: false)
    @State private var transfer = DriveTransfer()

    private var client: DriveClient { DriveClient(host: model.library.host) }

    var body: some View {
        NavigationStack {
            DriveTable(rows: table.rows, selection: $selection, sort: $table.sort,
                       transfer: transfer, client: client, showFolder: true,
                       open: { row in
                           if let f = row.folder {
                               window.search = ""
                               window.sidebar = .files
                               window.filesPath = [DriveCrumb(id: f.id, name: f.name)]
                           } else if let f = row.file {
                               transfer.quickLook(f, client: client)
                           }
                       },
                       menu: { ids in
                           let files = table.selected(ids).compactMap(\.file)
                           guard !files.isEmpty else { return [] }
                           return [.init("Quick Look") { transfer.quickLook(files[0], client: client) },
                                   .init("Download") { transfer.download(files, client: client) },
                                   .init("Share…") { transfer.share(files, client: client) }]
                       })
                .overlay {
                    if results.failed {
                        DriveLoadFailure(showingPrevious: !table.rows.isEmpty) { Task { await search() } }
                    } else if results.value != nil && table.rows.isEmpty {
                        ContentUnavailableView.search(text: query)
                    } else if results.value == nil {
                        ProgressView()
                    }
                }
                .quickLookPreview(Bindable(transfer).preview, in: transfer.previewItems)
                .driveTransferAlert(Bindable(transfer).failed)
                .navigationTitle("Search Files")
                .navigationSubtitle("“\(query)”")
        }
        .task(id: [client.host, query]) {
            table.setListing(DriveListing())
            selection = []
            results.clear()
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled else { return }
            await search()
        }
        .onChange(of: window.filesRefresh) { Task { await search() } }
    }

    private func search() async {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let fresh = await results.loadTable(foldersFirst: false, sort: table.sort) {
            try await client.search(trimmed)
        }
        guard let fresh else { return }
        table.install(fresh)
        selection = Set(table.selected(selection).map(\.id))
    }
}
