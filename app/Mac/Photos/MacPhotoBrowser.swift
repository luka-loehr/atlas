import SwiftUI
import AppKit

/// A set of photos as a grid, and the viewer over it: the library, an
/// album, a person, a special collection. It owns the selection and offers
/// what can be done with it in four places that always agree: the menu
/// bar's Image menu, the toolbar, the context menu and the keyboard.
struct MacPhotoBrowser: View {
    let source: PhotoSource
    @AppStorage("showScreenshotsInLibrary") private var showScreenshots = true
    /// Search results come with their photos.
    var given: [Asset]? = nil
    var givenRevision = 0
    /// Optional matched speech/scene snippets keyed by asset ID (from Search).
    var searchSnippets: [String: PhotoClient.SearchSnippet] = [:]
    /// Floats over the top of the grid, under the toolbar (how a search was
    /// read), as on the iPhone: the photos scroll on beneath it.
    var header: AnyView? = nil
    /// How a search was read, as pills in the toolbar's title spot: in the
    /// toolbar itself, where they take clicks (drawn under it, its strip
    /// took them, and a person's pill did not open them).
    var pills: AnyView? = nil
    /// A person's page names them; only in the grid, not over the viewer.
    var onRename: (() -> Void)? = nil

    @Environment(AppModel.self) private var model
    @Environment(MacWindowState.self) private var window

    @State private var assets: [Asset] = []
    @State private var revision = 0
    @State private var loaded = false
    @State private var displayedPerson: Int64?
    @State private var personFailed = false
    @State private var selection: Set<String> = []
    /// The photo the viewer shows; nil while the grid is up.
    @State private var viewing: String?
    @State private var reveal: String?
    /// What the grid shows while it scrolls (the month at the top, the
    /// days on screen). In an object of its own that only the header reads:
    /// as state of the browser, every change while scrolling re-evaluated
    /// the whole browser and laid the window out again.
    @State private var viewport = GridViewport()
    @State private var busy = false
    @State private var changeFailed = false
    @State private var deleting: [String]?
    @State private var emptyingTrash = false
    @State private var albumAdd: AlbumAdd?
    @State private var shareLink: ShareLinkItem?
    @State private var renamingAlbum = false
    @State private var deletingAlbum = false
    @State private var albumTitle: String?
    @State private var unlocked = false

    private var library: Library { model.library }
    private var client: PhotoClient { library.client }

    var body: some View {
        content
            // the Library draws its own title over the photos, as on the iPhone
            .navigationTitle(ownTitle ? "" : title)
            .navigationSubtitle(ownTitle ? "" : subtitle)
            .toolbar { toolbar }
            .inspector(isPresented: Bindable(window).showInspector) {
                inspector.inspectorColumnWidth(min: 260, ideal: 300, max: 420)
            }
            .focusedSceneValue(\.photoActions, gated ? nil : actions(for: targetIDs))
            .task(id: window.pendingPhotoID) {
                guard source == .library, let id = window.pendingPhotoID else { return }
                for _ in 0..<50 where shown.isEmpty {
                    try? await Task.sleep(for: .milliseconds(100))
                }
                if shown.contains(where: { $0.id == id }) {
                    viewing = id
                }
                window.pendingPhotoID = nil
            }
            .task(id: source) { await load() }
            .onChange(of: givenRevision) { if let given { applySearch(given) } }
            .onChange(of: shownRevision) {
                guard source == .library || source == .screenshots else { return }
                if !selection.isEmpty { selection.formIntersection(Set(shown.map(\.id))) }
                if let viewing, !shown.contains(where: { $0.id == viewing }) { self.viewing = nil }
                syncInspector()
            }
            .onChange(of: selection) { syncInspector() }
            .onChange(of: viewing) { syncInspector() }
            .modifier(ViewerChrome(open: viewing != nil, window: window))
            .onReceive(NotificationCenter.default.publisher(for: .atlasRelock)) { _ in
                if source == .special(.locked) { unlocked = false; viewing = nil }
            }
            .onReceive(NotificationCenter.default.publisher(for: .atlasAlbumsChanged)) { _ in
                Task { await model.loadAlbums(); if case .album = source { await load() } }
            }
            .sheet(item: $albumAdd) { add in
                AddToAlbumSheet(library: library, ids: add.ids) { _ in
                    Task { await model.loadAlbums() }
                }
                .frame(minWidth: 380, idealWidth: 420, minHeight: 420, idealHeight: 520)
            }
            .sheet(item: $shareLink) { item in
                ShareLinkSheet(library: library, item: item)
                    .formStyle(.grouped)
                    .frame(minWidth: 420, idealWidth: 460, minHeight: 380, idealHeight: 480)
            }
            .confirmationDialog(deleteTitle, isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
                                titleVisibility: .visible) {
                Button(isTrash ? "Delete Permanently" : "Delete", role: .destructive) {
                    if let ids = deleting { delete(ids) }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text(isTrash ? "This can’t be undone."
                     : "\((deleting?.count ?? 0) == 1 ? "It stays" : "They stay") in Recently Deleted for 30 days.")
            }
            .confirmationDialog("Delete All Items in Recently Deleted?", isPresented: $emptyingTrash, titleVisibility: .visible) {
                Button("Delete All", role: .destructive) {
                    run(reload: true) { try await client.emptyTrash() }
                }
            } message: {
                Text("All \(assets.count.formatted()) items will be deleted permanently. This can’t be undone.")
            }
            .albumNameAlert("Rename Album", isPresented: $renamingAlbum, initial: albumName) { name in
                guard case .album(let album) = source, !name.isEmpty else { return }
                run(reload: false) {
                    try await client.renameAlbum(album.id, to: name)
                    albumTitle = name
                    NotificationCenter.default.post(name: .atlasAlbumsChanged, object: nil)
                }
            }
            .confirmationDialog("Delete Album “\(albumName)”?", isPresented: $deletingAlbum, titleVisibility: .visible) {
                Button("Delete Album", role: .destructive) { deleteAlbum() }
            } message: {
                Text("The photos stay in your library.")
            }
            .changeFailedAlert($changeFailed)
    }

    // MARK: - Content

    @ViewBuilder
    private var content: some View {
        if gated {
            ContentUnavailableView {
                Label("Locked", systemImage: "lock.fill")
            } description: {
                Text("Unlock with Touch ID or your password to see these photos.")
            } actions: {
                Button("Unlock") { Task { await unlock() } }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
            }
            .task { await unlock() }
        } else {
            photos.overlay(alignment: .topLeading) {
                // a search's pills take the title's place, top left
                if let header, viewing == nil {
                    header
                        .padding(.top, selection.isEmpty ? 0 : 52)
                        .padding(.leading, window.topLeadingClearance)
                        .padding(.trailing, 440)
                        .ignoresSafeArea(edges: .top)
                }
            }
            .overlay(alignment: .topLeading) {
                if case .person(let person) = source, viewing == nil, selection.isEmpty {
                    PersonTitle(library: library, person: person)
                    .allowsHitTesting(false)
                }
                if libraryHeader {
                    LibraryTitle(viewport: viewport, fallback: countText, clearance: window.topLeadingClearance)
                }
            }
        }
    }

    /// The grid, or the viewer over it.
    private var photos: some View {
        ZStack {
            if personFailed {
                ServerUnavailableView()
            } else if shown.isEmpty {
                if source == .screenshots && !model.photoIndex.ready && !model.session.isDemoMode {
                    if model.photoIndex.failed {
                        ServerUnavailableView()
                    } else { ProgressView() }
                } else if loaded || (source == .library && library.loaded) {
                    PhotoSourceEmpty(source: source, online: library.online)
                } else {
                    ProgressView()
                }
            } else {
                MacPhotoGrid(assets: shown, revision: shownRevision, cellSize: GridZoom.sizes[window.zoom],
                             // every grid reads like the library: oldest at the top,
                             // opened at the newest end
                             selection: $selection, startAtEnd: true, personID: displayedPerson, reveal: reveal,
                             onOpen: { open($0) },
                             menu: { contextMenu($0) },
                             onTopIndex: { i in
                                 guard source == .library else { return }
                                 let label = shown[safe: i].flatMap { library.position(of: $0.id) }.flatMap { library.month(at: $0)?.label }
                                 if label != viewport.topMonth { viewport.topMonth = label }
                             },
                             onVisible: { lo, hi in
                                 guard source == .library else { return }
                                 let days = Self.days(shown, lo, hi)
                                 if days != viewport.days { viewport.days = days }
                             },
                             onFavoriteKey: { actions(for: targetIDs).toggleFavorite?() },
                             onZoom: { step in withAnimation(.snappy) { step > 0 ? window.zoomIn() : window.zoomOut() } })
                    // up to the window's top edge, under the floating toolbar
                    .ignoresSafeArea(edges: .top)
                    .opacity(viewing == nil ? 1 : 0)
                    .allowsHitTesting(viewing == nil)
                    .accessibilityHidden(viewing != nil)
            }
            if let viewing {
                MacViewer(library: library, assets: shown, current: Binding(get: { viewing }, set: { self.viewing = $0 }),
                          searchSnippets: searchSnippets,
                          onClose: closeViewer,
                          onFavorite: { actions(for: [viewing]).toggleFavorite?() })
                    // the window's full height, up to its top edge: the
                    // toolbar's glass floats over the photo, as on the
                    // iPhone. Not under the sidebar, which floats on the
                    // left: the previous arrow would hide behind it
                    .ignoresSafeArea(edges: [.top, .bottom])
                    .transition(.opacity)
            }
            if busy { BusyOverlay() }
        }
        .animation(.easeOut(duration: 0.18), value: viewing)
    }

    @ViewBuilder
    private var inspector: some View {
        if let asset = window.inspected {
            InfoSheet(library: library, asset: asset, searchSnippet: searchSnippets[asset.id])
                .environment(\.openPerson, OpenPersonAction { person in window.open(person) })
        } else {
            ContentUnavailableView(selection.count > 1 ? "\(selection.count.formatted()) Items Selected" : "No Selection",
                                   systemImage: "info.circle",
                                   description: Text(selection.count > 1 ? "" : "Select a photo to see where and how it was taken."))
        }
    }

    // MARK: - Toolbar


    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        if let pills, viewing == nil, selection.isEmpty {
            ToolbarItem(placement: .navigation) { pills }
                .sharedBackgroundVisibility(.hidden)
        }
        if viewing != nil, window.viewerChrome {
            ToolbarItem(placement: .navigation) {
                Button("Back", systemImage: "chevron.backward") { closeViewer() }
                    .help("Back to \(source == .library ? "Library" : title)")
                    .keyboardShortcut(.escape, modifiers: [])
            }
            // when the photo was taken, in a glass pill of its own over the
            // photo (the iPhone's date chip), not as the window's title
            ToolbarSpacer(.fixed, placement: .navigation)
            ToolbarItem(placement: .navigation) {
                VStack(alignment: .leading, spacing: 0) {
                    Text(title).font(.headline)
                    if !subtitle.isEmpty {
                        Text(subtitle).font(.caption).foregroundStyle(.secondary)
                    }
                }
                .lineLimit(1)
                .padding(.horizontal, 14)
                .frame(minHeight: 34)
                .glassEffect(.regular, in: .capsule)
                .accessibilityElement(children: .combine)
                .accessibilityAddTraits(.isHeader)
            }
            .sharedBackgroundVisibility(.hidden)
        }
        if let onRename, case .person(let person) = source, viewing == nil {
            ToolbarItem(placement: .primaryAction) {
                Button("Rename…", systemImage: "pencil", action: onRename)
                    .help(person.isPet ? "Name This Pet" : "Name This Person")
            }
        }
        if !gated, viewing == nil || window.viewerChrome {
            let a = actions(for: targetIDs)
            ToolbarItemGroup(placement: .primaryAction) {
                if case .album = source, viewing == nil {
                    Menu("Album", systemImage: "ellipsis.circle") {
                        if library.sharing {
                            Button("Share Album as Link…", systemImage: "link") { shareAlbum() }
                        }
                        Button("Rename Album…", systemImage: "pencil") { renamingAlbum = true }
                        Divider()
                        Button("Delete Album…", systemImage: "trash", role: .destructive) { deletingAlbum = true }
                    }
                    .help("Album")
                }
                if source == .special(.trash), viewing == nil {
                    Button("Delete All…") { emptyingTrash = true }
                        .disabled(assets.isEmpty)
                }
                if let restore = a.restore {
                    Button(restore.title, systemImage: "arrow.uturn.backward") { restore.run() }
                        .help(restore.title)
                        .disabled(targetIDs.isEmpty)
                }
                if a.toggleFavorite != nil || targetIDs.isEmpty {
                    Button(a.allFavorite ? "Unfavorite" : "Favorite", systemImage: a.allFavorite ? "heart.fill" : "heart") {
                        a.toggleFavorite?()
                    }
                    .help(a.allFavorite ? "Unfavorite" : "Favorite")
                    .disabled(a.toggleFavorite == nil)
                }
                Button("Share", systemImage: "square.and.arrow.up") { a.share?() }
                    .help("Share")
                    .disabled(a.share == nil)
                Button("Delete", systemImage: "trash") { a.delete?() }
                    .help(isTrash ? "Delete Permanently" : "Delete")
                    .disabled(a.delete == nil)
            }
            ToolbarItem(placement: .primaryAction) {
                Button("Info", systemImage: "info.circle") { window.showInspector.toggle() }
                    .help(window.showInspector ? "Hide Info" : "Show Info")
            }
        }
    }

    // MARK: - What is shown

    private var shown: [Asset] {
        switch source {
        case .library: return showScreenshots ? library.assets : model.photoIndex.timeline(library, screenshots: false)
        case .screenshots: return model.photoIndex.timeline(library, screenshots: true)
        default: return assets
        }
    }

    private var shownRevision: Int {
        guard source == .library || source == .screenshots else { return revision }
        if source == .library && showScreenshots { return library.revision }
        return ~(library.revision &+ model.photoIndex.screenshotRevision)
    }
    private var isTrash: Bool { source == .special(.trash) }
    private var gated: Bool { source == .special(.locked) && !unlocked }

    /// What the commands act on: the photo in the viewer, else the
    /// selection, in timeline order.
    private var targetIDs: [String] {
        if let viewing { return [viewing] }
        return lookup(selection).map(\.id)
    }

    /// The assets of `ids` in the order shown, without walking the whole
    /// library: the library answers positions from its index.
    private func lookup<S: Sequence>(_ ids: S) -> [Asset] where S.Element == String {
        if source == .library && showScreenshots {
            return ids.compactMap { library.position(of: $0) }.sorted().compactMap { library.assets[safe: $0] }
        }
        let set = Set(ids)
        return set.isEmpty ? [] : shown.filter { set.contains($0.id) }
    }

    private var viewed: Asset? { viewing.flatMap { lookup([$0]).first } }

    private var albumName: String {
        if let albumTitle { return albumTitle }
        if case .album(let album) = source { return album.title }
        return ""
    }

    private var title: String {
        if let asset = viewed {
            return asset.takenAt?.formatted(date: .long, time: .omitted) ?? "No Date"
        }
        switch source {
        case .library: return "Library"
        case .screenshots: return "Screenshots"
        case .special(let kind): return kind.title
        case .album: return albumName
        case .person(let person): return person.displayName
        case .search(let q): return "“\(q)”"
        }
    }

    private var subtitle: String {
        if let asset = viewed {
            return asset.takenAt?.formatted(date: .omitted, time: .shortened) ?? ""
        }
        if !selection.isEmpty { return "\(selection.count.formatted()) of \(countText) Selected" }
        if source == .library, let month = viewport.topMonth { return month }
        if isTrash, !assets.isEmpty { return "\(countText) · Deleted permanently after 30 days" }
        return shown.isEmpty ? "" : countText
    }

    /// The Library's header is drawn over the photos while the grid shows
    /// and nothing is selected (a selection keeps its count in the title).
    private var libraryHeader: Bool { source == .library && viewing == nil && selection.isEmpty }

    /// The window title gives way to the Library's header or a search's pills.
    private var ownTitle: Bool {
        if viewing != nil { return true }
        guard selection.isEmpty else { return false }
        if case .person = source { return true }
        return libraryHeader || header != nil || pills != nil
    }

    /// The days from the first to the last photo on screen: "26–28 Sept 2026".
    private static func days(_ assets: [Asset], _ lo: Int, _ hi: Int) -> String? {
        guard lo <= hi, hi < assets.count,
              let from = assets[lo].takenAt ?? assets[hi].takenAt,
              let to = assets[hi].takenAt else { return nil }
        return DayRange.text(from, to)
    }

    private var countText: String {
        let n = shown.count
        return n == 1 ? "1 Item" : "\(n.formatted()) Items"
    }

    private func syncInspector() {
        let id = viewing ?? (selection.count == 1 ? selection.first : nil)
        let asset = id.flatMap { lookup([$0]).first }
        if window.inspected != asset { window.inspected = asset }
    }

    // MARK: - Loading

    private func applySearch(_ items: [Asset]) {
        guard !loaded || assets != items else { return }
        assets = items
        revision &+= 1
        loaded = true
        if !selection.isEmpty { selection.formIntersection(Set(items.map(\.id))) }
        if let viewing, !items.contains(where: { $0.id == viewing }) { self.viewing = nil }
    }

    private func load() async {
        if case .person(let person) = source {
            personFailed = false
            if displayedPerson != person.id {
                selection.removeAll()
                viewing = nil
                reveal = nil
                displayedPerson = person.id
            }
            if given == nil, let ids = model.photoIndex.ids(for: person.id), library.loaded {
                let timeline = library.assets
                let local = ids.compactMap { library.position(of: $0) }.sorted().compactMap { timeline[safe: $0] }
                if !local.isEmpty { applySearch(local) }
                if local.count == ids.count && !local.isEmpty { return }
            }
        }
        if let given {
            applySearch(given)
            return
        }
        do {
            let fresh: [Asset]
            switch source {
            case .library, .screenshots:
                loaded = true
                return
            case .special(.favorites): fresh = try await client.collection("/library/favorites")
            case .special(.videos): fresh = try await client.collection("/library/videos")
            case .special(.archive): fresh = try await client.listArchive()
            case .special(.locked): fresh = try await client.listLocked()
            case .special(.trash): fresh = try await client.listTrash()
            case .album(let album): fresh = try await client.albumAssets(album.id)
            case .person(let person): fresh = try await client.personAssets(person.id)
            case .search: fresh = []
            }
            guard !Task.isCancelled else { return }
            let ordered = fresh.timelineOrdered()
            if ordered != assets {
                assets = ordered
                revision &+= 1
                selection.formIntersection(Set(ordered.map(\.id)))
            }
        } catch {
            guard !Task.isCancelled else { return }
            if case .person = source { personFailed = true }
        }
        loaded = true
    }

    private func unlock() async {
        guard !unlocked else { return }
        unlocked = await Biometric.authenticate(reason: "show your Locked photos")
        if unlocked { await load() }
    }

    // MARK: - Viewer

    private func open(_ asset: Asset) {
        reveal = nil
        viewing = asset.id
        if window.showInspector { window.inspected = asset }
    }

    private func closeViewer() {
        guard let id = viewing else { return }
        viewing = nil
        MediaCache.shared.viewerClosed()
        // back in the grid, scrolled to the photo last shown, nothing
        // selected: viewing a photo is not choosing it
        selection = []
        reveal = id
    }

    // MARK: - Actions

    /// Everything that can be done with `ids` here, for the menu bar, the
    /// toolbar, the context menu and the keyboard.
    private func actions(for ids: [String]) -> PhotoActions {
        let set = Set(ids)
        let items = lookup(ids)
        let allFavorite = !items.isEmpty && items.allSatisfy(\.isFavorite)
        var a = PhotoActions(count: ids.count, allFavorite: allFavorite)
        guard !ids.isEmpty else { return a }
        if viewing == nil { a.open = { if let first = items.first { open(first) } } }
        let kind: SpecialKind? = if case .special(let k) = source { k } else { nil }
        let inTrash = kind == .trash
        if !inTrash && kind != .locked {
            a.toggleFavorite = {
                let value = !allFavorite
                run(removes: kind == .favorites && !value ? ids : []) {
                    try await client.favorite(ids, value)
                    library.setFavorite(set, value)
                    if source != .library { markFavorite(set, value) }
                }
            }
            a.addToAlbum = { albumAdd = AlbumAdd(ids: ids) }
            if library.sharing {
                a.shareLink = { shareLink = ShareLinkItem(title: ShareLinkItem.title(for: items), ids: ids) }
            }
            a.share = { MacShare.share(items, client: client) { busy = $0 } }
            a.export = { MacShare.export(items, client: client) { busy = $0 } }
        }
        if case .album(let album) = source {
            a.removeFromAlbum = {
                run(removes: ids) {
                    try await client.removeFromAlbum(album.id, ids)
                    NotificationCenter.default.post(name: .atlasAlbumsChanged, object: nil)
                }
            }
        }
        switch kind {
        case .archive:
            a.restore = ("Unarchive", { run(removes: ids, refreshLibrary: true) { try await client.archive(ids, false) } })
        case .locked:
            a.restore = ("Unlock", { run(removes: ids, refreshLibrary: true) { try await client.lock(ids, false) } })
        case .trash:
            a.restore = ("Recover", { run(removes: ids, refreshLibrary: true) { try await client.restore(ids) } })
        default:
            a.archive = {
                run(removes: ids) {
                    try await client.archive(ids, true)
                    library.removeLocally(set)
                }
            }
            a.lock = {
                run(removes: ids) {
                    try await client.lock(ids, true)
                    library.removeLocally(set)
                }
            }
        }
        if kind != .locked { a.delete = { deleting = ids } }
        return a
    }

    private func contextMenu(_ ids: Set<String>) -> NSMenu? {
        let ordered = lookup(ids).map(\.id)
        let a = actions(for: ordered)
        var items: [NSMenuItem] = []
        if let open = a.open, ordered.count == 1 { items.append(BlockMenuItem("Open", open)) }
        items.append(.separator())
        if let fav = a.toggleFavorite {
            items.append(BlockMenuItem(a.allFavorite ? "Unfavorite" : "Favorite", symbol: a.allFavorite ? "heart.slash" : "heart", fav))
        }
        if a.addToAlbum != nil {
            let addItem = NSMenuItem(title: "Add to Album", action: nil, keyEquivalent: "")
            addItem.image = NSImage(systemSymbolName: "rectangle.stack.badge.plus", accessibilityDescription: nil)
            var albumItems: [NSMenuItem] = [BlockMenuItem("New Album…") { albumAdd = AlbumAdd(ids: ordered) }, .separator()]
            for album in model.userAlbums {
                albumItems.append(BlockMenuItem(album.title) { add(ordered, to: album) })
            }
            addItem.submenu = NSMenu(items: albumItems)
            items.append(addItem)
        }
        if let remove = a.removeFromAlbum { items.append(BlockMenuItem("Remove from Album", symbol: "rectangle.stack.badge.minus", remove)) }
        items.append(.separator())
        if let share = a.share { items.append(BlockMenuItem("Share…", symbol: "square.and.arrow.up", share)) }
        if let link = a.shareLink { items.append(BlockMenuItem("Share as Link…", symbol: "link", link)) }
        if let export = a.export {
            items.append(BlockMenuItem(ordered.count == 1 ? "Export Original…" : "Export \(ordered.count.formatted()) Originals…",
                                       symbol: "square.and.arrow.down", export))
        }
        items.append(.separator())
        if let restore = a.restore { items.append(BlockMenuItem(restore.title, symbol: "arrow.uturn.backward", restore.run)) }
        if let archive = a.archive { items.append(BlockMenuItem("Archive", symbol: "archivebox", archive)) }
        if let lock = a.lock { items.append(BlockMenuItem("Lock", symbol: "lock", lock)) }
        items.append(.separator())
        if let delete = a.delete { items.append(BlockMenuItem(isTrash ? "Delete Permanently…" : "Delete…", symbol: "trash", destructive: true, delete)) }
        return NSMenu(items: items)
    }

    private var deleteTitle: String {
        let n = deleting?.count ?? 0
        let what = n == 1 ? "1 Item" : "\(n.formatted()) Items"
        return isTrash ? "Delete \(what) Permanently?" : "Delete \(what)?"
    }

    private func delete(_ ids: [String]) {
        let set = Set(ids)
        if isTrash {
            run(removes: ids) { try await client.deletePermanent(ids) }
        } else {
            run(removes: ids) {
                try await client.trash(ids)
                library.removeLocally(set)
            }
        }
    }

    private func add(_ ids: [String], to album: Album) {
        run {
            try await client.addToAlbum(album.id, ids)
            Haptics.success()
            NotificationCenter.default.post(name: .atlasAlbumsChanged, object: nil)
        }
    }

    private func shareAlbum() {
        guard case .album(let album) = source else { return }
        shareLink = ShareLinkItem(title: albumName, album: album.id)
    }

    private func deleteAlbum() {
        guard case .album(let album) = source else { return }
        run {
            try await client.deleteAlbum(album.id)
            await model.loadAlbums()
            window.sidebar = .library
        }
    }

    private func markFavorite(_ ids: Set<String>, _ value: Bool) {
        var next = assets
        for i in next.indices where ids.contains(next[i].id) { next[i].favorite = value }
        assets = next
        revision &+= 1
    }

    /// Runs a change on the server; what left this collection leaves the
    /// grid (and the viewer moves on to the next photo).
    private func run(removes: [String] = [], refreshLibrary: Bool = false, reload: Bool = false,
                     _ op: @escaping () async throws -> Void) {
        busy = true
        Task {
            defer { busy = false }
            do {
                try await op()
                if !removes.isEmpty { removeShown(Set(removes)) }
                if reload { await load() }
                if refreshLibrary { await library.refresh() }
            } catch {
                changeFailed = true
            }
        }
    }

    private func removeShown(_ ids: Set<String>) {
        let list = shown
        if let viewing, ids.contains(viewing) {
            // on to the next photo, as Photos does; the grid when none is left
            let i = list.firstIndex { $0.id == viewing } ?? 0
            let rest = list.filter { !ids.contains($0.id) }
            self.viewing = rest.isEmpty ? nil : rest[min(i, rest.count - 1)].id
        }
        selection.subtract(ids)
        if source != .library {
            assets.removeAll { ids.contains($0.id) }
            revision &+= 1
        }
    }
}

/// What the grid shows while it scrolls.
@MainActor @Observable
final class GridViewport {
    var topMonth: String?
    var days: String?
}

/// Keep the portrait over the grid, centered in the unified toolbar.
/// Reserve the trailing controls and let the list carry the full name
/// when the photo column is too narrow for a second label.
private struct PersonTitle: View {
    let library: Library
    let person: Person

    var body: some View {
        GeometryReader { pane in
            let available = pane.size.width - 560
            if available >= 36 {
                HStack(spacing: 7) {
                    FaceCircle(library: library, person: person)
                        .frame(width: 26, height: 26)
                    if available >= 96 {
                        Text(person.displayName)
                            .font(.headline)
                            .lineLimit(1)
                    }
                }
                .padding(.leading, 5)
                .padding(.trailing, available >= 96 ? 12 : 5)
                .frame(height: 36)
                .glassEffect(.regular, in: .capsule)
                .frame(maxWidth: available, alignment: .leading)
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(person.displayName)
                .accessibilityIdentifier("personTitle")
                .accessibilityAddTraits(.isHeader)
                .padding(.leading, 12)
                .frame(height: 52)
            }
        }
        .ignoresSafeArea(edges: .top)
    }
}

/// As the iPhone's Library: a large white title and the days on screen,
/// with a soft shadow, at the top left over the photos.
private struct LibraryTitle: View {
    let viewport: GridViewport
    let fallback: String
    let clearance: CGFloat

    var body: some View {
        VStack(alignment: .leading, spacing: -2) {
            Text("Library")
                .font(.system(size: 30, weight: .bold))
            Text(viewport.days ?? fallback)
                .font(.title3.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(.white)
        .shadow(color: .black.opacity(0.25), radius: 6)
        .padding(.leading, 20 + clearance)
        .padding(.top, 6)
        .ignoresSafeArea(edges: .top)
        .allowsHitTesting(false)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

/// The viewer's controls hidden (a click on the photo): its own toolbar
/// items go, and the window's search field with them; the window's buttons
/// and the sidebar button stay while the sidebar shows, and go with the
/// whole toolbar when it is folded away. The viewer opens with them shown.
private struct ViewerChrome: ViewModifier {
    let open: Bool
    let window: MacWindowState

    private var hidden: Bool { open && !window.viewerChrome }

    func body(content: Content) -> some View {
        content
            .onChange(of: open) { window.viewerChrome = true }
            // a person's page has its own back button (to People): while the
            // viewer is open only the viewer's shows
            .navigationBarBackButtonHidden(open)
            .toolbar(hidden && window.columns == .detailOnly ? .hidden : .automatic, for: .windowToolbar)
            // a `.searchable` field cannot be left out: its AppKit item hides
            .onChange(of: hidden, initial: true) { _, h in Self.hideSearchField(h) }
            .onDisappear {
                window.viewerChrome = true
                Self.hideSearchField(false)
            }
    }

    /// At once, as the other controls. The item stays in the toolbar:
    /// hiding the item itself makes the toolbar lay itself out again, and the
    /// field and its text fly back in. What hides is the glass pill the
    /// toolbar draws around the field (its platter), with the field inside:
    /// one view among the toolbar's, placed by frame, so nothing moves.
    private static func hideSearchField(_ hidden: Bool) {
        for case let item as NSSearchToolbarItem in NSApp.keyWindow?.toolbar?.items ?? [] {
            if item.isHidden { item.isHidden = false }
            var pill: NSView = item.searchField
            var up = pill.superview
            while let v = up {
                if String(describing: type(of: v)).contains("Platter") { pill = v; break }
                up = v.superview
            }
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            if pill.isHidden != hidden { pill.isHidden = hidden }
            CATransaction.commit()
        }
    }
}
