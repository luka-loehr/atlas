import SwiftUI

/// The list stays mounted when the detail pane changes or a search starts.
struct PeopleList: View {
    @Environment(AppModel.self) private var model
    let humans: [Person]
    let pets: [Person]
    let selected: Int64?
    let onOpen: (Person) -> Void
    let onRename: (Person) -> Void
    let onHide: (Person) -> Void

    var body: some View {
        ScrollViewReader { reader in
            ScrollView {
                LazyVStack(spacing: 0) {
                    rows(humans)
                    if !pets.isEmpty {
                        Text("Pets").font(.headline)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.horizontal, 16).padding(.vertical, 10)
                    }
                    rows(pets)
                }
            }
            .slimScrollIndicator()
            .overlay(alignment: .top) { RowSeparator() }
            .onChange(of: selected, initial: true) { _, id in
                if let id { reader.scrollTo(id) }
            }
        }
    }

    private func rows(_ group: [Person]) -> some View {
        ForEach(group) { person in
            let active = selected == person.id
            Button { onOpen(person) } label: {
                HStack(spacing: 10) {
                    FaceCircle(library: model.library, person: person)
                        .frame(width: 40, height: 40)
                    VStack(alignment: .leading, spacing: 3) {
                        Text(person.displayName)
                            .font(.body.weight(.medium))
                            .fixedSize(horizontal: false, vertical: true)
                        Text(person.photos == 1 ? "1 photo" : "\(person.photos.formatted()) photos")
                            .font(.callout).monospacedDigit().foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.leading, 16).padding(.trailing, 18)
                .padding(.vertical, 8)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .background(active ? Color.gray.opacity(0.23) : Color.clear)
            .overlay(alignment: .bottom) { RowSeparator() }
            .accessibilityAddTraits(active ? .isSelected : [])
            .contextMenu {
                Button("Rename…") { onRename(person) }
                Button("Hide") { onHide(person) }
            }
            .id(person.id)
        }
    }
}

struct PersonPhotos: View {
    let person: Person
    let query: String
    @Environment(AppModel.self) private var model
    private struct Request: Equatable { let id: Int64; let query: String }
    @State private var resultOwner: Int64?
    @State private var found: PhotoClient.SearchResult?
    @State private var failed = false
    @State private var revision = 0

    var body: some View {
        Group {
            if query.isEmpty {
                MacPhotoBrowser(source: .person(person))
            } else if resultOwner == person.id, let found {
                if found.items.isEmpty {
                    ContentUnavailableView.search(text: query)
                } else {
                    MacPhotoBrowser(source: .person(person), given: found.items,
                                    givenRevision: revision, searchSnippets: found.snippetsByAsset)
                }
            } else if failed {
                ServerUnavailableView()
            } else {
                ProgressView()
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: Request(id: person.id, query: query)) {
            failed = false
            if query.isEmpty || resultOwner != person.id { found = nil }
            resultOwner = person.id
            guard !query.isEmpty else { return }
            let library = model.library
            let client = library.client
            do {
                let allowed: Set<String>
                if let ids = model.photoIndex.ids(for: person.id) {
                    allowed = ids
                } else {
                    let assets = try await client.personAssets(person.id)
                    try Task.checkCancellation()
                    allowed = Set(assets.map(\.id))
                }
                if var local = model.photoIndex.preview(query, in: library) {
                    local.items.removeAll { !allowed.contains($0.id) }
                    if !local.items.isEmpty { found = local; revision &+= 1 }
                }
                var answer = try await client.search(query, person: person.id)
                guard !Task.isCancelled, client.host == library.host else { return }
                // Demo mode and older servers can return global hits.
                answer.items = answer.items.filter { allowed.contains($0.id) }.timelineOrdered()
                found = answer
                revision &+= 1
            } catch {
                if !Task.isCancelled { found = nil; failed = true }
            }
        }
    }
}
