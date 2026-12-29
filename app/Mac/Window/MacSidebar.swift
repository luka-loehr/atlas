import SwiftUI
import UniformTypeIdentifiers

/// Files and the main photo destinations stay pinned above the scrolling
/// albums and utilities. The server controls stay pinned below them.
struct MacSidebar: View {
    @Environment(AppModel.self) private var model
    @Environment(MacWindowState.self) private var window
    @Binding var newAlbum: Bool
    @AppStorage("sidebar.albums.expanded") private var albumsExpanded = true
    @State private var renaming: Album?
    @State private var deleting: Album?
    @State private var dropTarget: Int?
    @State private var changeFailed = false

    var body: some View {
        // a stack, not insets on the list: the list only gets the space
        // between the fixed rows, so nothing scrolls under them
        VStack(spacing: 0) {
            VStack(spacing: 0) {
                FixedRow(item: .library)
                FixedRow(item: .files)
                FixedRow(item: .people)
                FixedRow(item: .special(.favorites))
                FixedRow(item: .special(.videos))
            }
            .padding(.top, 4)
            .padding(.bottom, 6)
            list
            VStack(spacing: 0) {
                Divider().padding(.bottom, 6)
                if model.session.isDemoMode {
                    Button {
                        window.search = ""
                        window.sidebar = .server
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: "play.circle.fill")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(OnboardingContent.oceanBlue)
                            Text("Demo Mode")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(OnboardingContent.oceanBlue)
                            Spacer()
                            Text("Exit")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(OnboardingContent.oceanBlue.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
                    }
                    .buttonStyle(.plain)
                    .padding(.horizontal, 10)
                    .padding(.bottom, 4)
                    .help("Open Demo Mode settings to exit")
                }
                if model.library.sharing { FixedRow(item: .sharedLinks) }
                FixedRow(item: .server)
            }
            .padding(.top, 4)
            .padding(.bottom, 10)
        }
    }

    private var list: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                Button {
                    albumsExpanded.toggle()
                } label: {
                    HStack {
                        Text("Albums")
                        Spacer()
                        Image(systemName: albumsExpanded ? "chevron.down" : "chevron.right")
                    }
                    .font(.headline).foregroundStyle(.secondary)
                    .padding(.horizontal, 16).frame(height: 32)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                if albumsExpanded {
                    row(.screenshots)
                    ForEach(model.userAlbums) { album in
                        let selected = !window.isSearching && window.sidebar == .album(album.id)
                        Button {
                            window.search = ""
                            window.sidebar = .album(album.id)
                        } label: {
                            HStack {
                                Label(album.title, systemImage: "rectangle.stack").lineLimit(1)
                                Spacer(minLength: 4)
                                Text(album.count, format: .number)
                                    .monospacedDigit().font(.caption).foregroundStyle(.secondary)
                                    .fixedSize()
                            }
                            .sidebarLine()
                            .background(selected || dropTarget == album.id ? Color.gray.opacity(0.23) : Color.clear)
                        }
                        .buttonStyle(.plain)
                        .accessibilityAddTraits(selected ? .isSelected : [])
                        .contextMenu {
                            if model.library.sharing {
                                Button("Share Album as Link…") { window.sidebar = .album(album.id) }
                            }
                            Button("Rename Album…") { renaming = album }
                            Divider()
                            Button("Delete Album…", role: .destructive) { deleting = album }
                        }
                        .onDrop(of: [.atlasAssetIDs], isTargeted: Binding(
                            get: { dropTarget == album.id },
                            set: { dropTarget = $0 ? album.id : (dropTarget == album.id ? nil : dropTarget) })) { providers in
                            drop(providers, on: album)
                        }
                    }
                    Button { newAlbum = true } label: {
                        Label("New Album…", systemImage: "plus")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .sidebarLine()
                }
                Text("Utilities").font(.headline).foregroundStyle(.secondary)
                    .padding(.horizontal, 16).frame(height: 32)
                row(.special(.archive))
                row(.special(.locked))
                row(.special(.trash))
                row(.filesTrash)
            }
        }
        .slimScrollIndicator()
        .albumNameAlert("Rename Album", isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } }),
                        initial: renaming?.title ?? "") { title in
            guard let album = renaming, !title.isEmpty else { return }
            change { try await model.library.client.renameAlbum(album.id, to: title) }
        }
        .confirmationDialog("Delete Album “\(deleting?.title ?? "")”?",
                            isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
                            titleVisibility: .visible, presenting: deleting) { album in
            Button("Delete Album", role: .destructive) {
                if window.sidebar == .album(album.id) { window.sidebar = .library }
                change { try await model.library.client.deleteAlbum(album.id) }
            }
        } message: { _ in
            Text("The photos stay in your library.")
        }
        .changeFailedAlert($changeFailed)
    }

    private func row(_ item: SidebarItem) -> some View {
        FixedRow(item: item)
    }

    private func change(_ op: @escaping () async throws -> Void) {
        Task {
            do {
                try await op()
                await model.loadAlbums()
                NotificationCenter.default.post(name: .atlasAlbumsChanged, object: nil)
            } catch {
                changeFailed = true
            }
        }
    }

    private func drop(_ providers: [NSItemProvider], on album: Album) -> Bool {
        let type = UTType.atlasAssetIDs.identifier
        let wanted = providers.filter { $0.hasItemConformingToTypeIdentifier(type) }
        guard !wanted.isEmpty else { return false }
        Task {
            var ids: [String] = []
            for provider in wanted {
                if let data = try? await provider.loadData(type), let id = String(data: data, encoding: .utf8) {
                    ids.append(id)
                }
            }
            guard !ids.isEmpty else { return }
            change {
                try await model.library.client.addToAlbum(album.id, ids)
                NSSound(named: "Pop")?.play()
            }
        }
        return true
    }
}

/// A sidebar row that stays put while the albums scroll: drawn like the
/// list's own rows (accent icon, full-width selection)
/// and selecting through the same binding.
private struct FixedRow: View {
    let item: SidebarItem
    @Environment(MacWindowState.self) private var window
    @Environment(\.appearsActive) private var active
    @State private var hovering = false

    private var selected: Bool { (window.sidebar ?? .library) == item && (!window.isSearching || item == .people) }

    var body: some View {
        Button {
            window.search = ""
            window.sidebar = item
        } label: {
            Label {
                Text(item.title)
            } icon: {
                Image(systemName: item.symbol)
                    .font(.system(size: 15))
                    .frame(width: 22)
                    .foregroundStyle(selected && active ? AnyShapeStyle(.white) : AnyShapeStyle(.tint))
            }
            .foregroundStyle(selected && active ? AnyShapeStyle(.white) : AnyShapeStyle(.primary))
            // as tall and as large as the list's rows (32 pt apart)
            .font(.system(size: 14))
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 18)
            .frame(height: 32)
            .background {
                Rectangle()
                    .fill(selected ? AnyShapeStyle(active ? AnyShapeStyle(.tint) : AnyShapeStyle(.quaternary))
                          : AnyShapeStyle(hovering ? AnyShapeStyle(.quinary) : AnyShapeStyle(.clear)))
            }
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .overlay(alignment: .bottom) {
            if item != .server { RowSeparator() }
        }
        .onHover { hovering = $0 }
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private extension View {
    func sidebarLine() -> some View {
        frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 18)
            .frame(minHeight: 32)
            .contentShape(.rect)
            .overlay(alignment: .bottom) { RowSeparator() }
    }
}

private extension NSItemProvider {
    func loadData(_ type: String) async throws -> Data? {
        try await withCheckedThrowingContinuation { cont in
            _ = loadDataRepresentation(forTypeIdentifier: type) { data, error in
                if let error { cont.resume(throwing: error) } else { cont.resume(returning: data) }
            }
        }
    }
}

/// A Divider in an overlay can inherit the enclosing split's horizontal axis.
struct RowSeparator: View {
    @Environment(\.displayScale) private var scale

    var body: some View {
        Rectangle().fill(Color(nsColor: .separatorColor))
            .frame(height: 1 / scale)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}
