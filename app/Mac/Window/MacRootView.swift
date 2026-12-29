import SwiftUI

/// A main window: the sidebar, what it selects, and the inspector.
struct MacRootView: View {
    @Environment(AppModel.self) private var model
    @Environment(Session.self) private var session
    @Environment(\.openWindow) private var openWindow
    @State private var window = MacWindowState()
    /// Where the window was, restored on the next launch.
    @SceneStorage("sidebar") private var savedSidebar: Data?
    @State private var newAlbum = false
    @State private var searchExample = SearchExample.placeholder
    @FocusState private var searchFocused: Bool
    @State private var linkError: String?

    var body: some View {
        Group {
            if session.isConnected {
                split
            } else {
                MacConnectView()
            }
        }
        .environment(window)
        .task(id: session.activeSessionKey) { await model.start() }
        .onOpenURL { url in
            // a link can come from any web page: it connects only once confirmed
            if let link = Session.connectLink(url) {
                model.connectLink = link
                return
            }
            guard session.isConnected, url.scheme == "atlas" else { return }
            let parts = url.pathComponents.filter { $0 != "/" }
            switch url.host() {
            case "search":
                let q = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                    .queryItems?.first { $0.name == "q" }?.value?
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    ?? parts.first?.trimmingCharacters(in: .whitespacesAndNewlines)
                    ?? ""
                if window.sidebar?.searchesFiles == true || window.sidebar == .people {
                    window.sidebar = .library
                }
                if !q.isEmpty {
                    window.search = q
                } else {
                    searchFocused = true
                }
            case "photo":
                guard let id = parts.first, !id.isEmpty else { return }
                window.search = ""
                window.sidebar = .library
                window.pendingPhotoID = id
            case "album":
                guard let id = parts.first.flatMap({ Int($0) }) else { return }
                window.search = ""
                window.sidebar = .album(id)
            default:
                break
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: .atlasNewWindow)) { _ in openWindow(id: "main") }
        .alert("Connect to \(model.connectLink?.host ?? "")?",
               isPresented: Binding(get: { model.connectLink != nil }, set: { if !$0 { model.connectLink = nil } }),
               presenting: model.connectLink) { link in
            Button("Connect") {
                Task {
                    do { try await session.connect(to: link.address, token: link.token) } catch {
                        linkError = error.localizedDescription
                    }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text(session.isConnected
                 ? "Atlas would stop using your current server. Only connect if you opened this link with “atlas connect”."
                 : "Only connect if you opened this link with “atlas connect”.")
        }
        .alert("Connection Failed", isPresented: Binding(get: { linkError != nil }, set: { if !$0 { linkError = nil } })) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(linkError ?? "")
        }
    }

    private var searchPrompt: String {
        if window.sidebar?.searchesFiles == true { return "Search Files" }
        if window.sidebar == .people {
            if let person = window.peoplePath.last { return "Search in " + person.displayName + "’s photos" }
            return "Search photos"
        }
        return searchExample
    }

    private var split: some View {
        NavigationSplitView(columnVisibility: Bindable(window).columns) {
            MacSidebar(newAlbum: $newAlbum)
                .navigationSplitViewColumnWidth(min: 180, ideal: 220, max: 320)
        } detail: {
            detail
        }
        // no bar: the title, buttons and search float over the photos, as
        // on the iPhone
        .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        .searchable(text: $window.search, placement: .toolbar,
                    prompt: searchPrompt)
        .searchFocused($searchFocused)
        .task(id: session.activeSessionKey) {
            #if DEBUG
            // ATLAS_QUERY=... opens a debug build with that search
            if let q = ProcessInfo.processInfo.environment["ATLAS_QUERY"], window.search.isEmpty { window.search = q }
            #endif
            searchExample = await SearchExample.make(client: model.library.client)
        }
        .focusedSceneValue(\.windowActions, WindowActions(
            state: window,
            newAlbum: { newAlbum = true },
            upload: window.isSearching ? nil : window.upload,
            newFolder: window.isSearching ? nil : window.newFolder,
            refresh: {
                if window.sidebar?.searchesFiles == true { window.filesRefresh += 1 }
                else { Task { await model.refresh() } }
            },
            find: { searchFocused = true }))
        .albumNameAlert("New Album", isPresented: $newAlbum) { title in
            guard !title.isEmpty else { return }
            Task {
                guard let album = try? await model.library.client.createAlbum(title) else { return }
                await model.loadAlbums()
                window.sidebar = .album(album.id)
            }
        }
        .onAppear(perform: restore)
        .onChange(of: model.library.host) { window.filesPath = [] }
        .onChange(of: window.sidebar) { _, item in
            savedSidebar = try? JSONEncoder().encode(item)
            window.inspected = nil
            window.upload = nil
            window.newFolder = nil
        }
    }

    @ViewBuilder
    private var detail: some View {
        let item = window.sidebar ?? .library
        Group {
            if window.isSearching && item != .people {
                if item.searchesFiles {
                    MacDriveSearch(query: window.search).id(model.library.host)
                } else {
                    MacSearchView(query: window.search).id(session.activeSessionKey)
                }
            } else {
                switch item {
                case .library:
                    MacPhotoBrowser(source: .library)
                case .screenshots:
                    MacPhotoBrowser(source: .screenshots)
                case .people:
                    MacPeopleView().id(session.activeSessionKey)
                case .special(let kind):
                    MacPhotoBrowser(source: .special(kind))
                case .album(let id):
                    if let album = model.albums.first(where: { $0.id == id }) {
                        MacPhotoBrowser(source: .album(album))
                    } else {
                        ProgressView()
                    }
                case .files:
                    MacDriveView().id(model.library.host)
                case .filesTrash:
                    MacDriveTrash().id(model.library.host)
                case .sharedLinks:
                    NavigationStack {
                        SharedLinksScreen(library: model.library).formStyle(.grouped)
                    }
                case .server:
                    MacServerView()
                }
            }
        }
        .id(window.isSearching && item != .people ? "search" : String(describing: item))
    }

    private func restore() {
        guard let data = savedSidebar, let item = try? JSONDecoder().decode(SidebarItem?.self, from: data) else { return }
        window.sidebar = item
    }
}
