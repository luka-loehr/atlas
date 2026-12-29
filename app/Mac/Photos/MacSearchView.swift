import SwiftUI

/// Show local matches immediately. The full search also understands places, dates and speech.
struct MacSearchView: View {
    let query: String
    @Environment(AppModel.self) private var model
    @Environment(MacWindowState.self) private var window
    @State private var result: PhotoClient.SearchResult?
    @State private var responseID = 0
    @State private var answered = ""
    @State private var failed = false

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                if let result {
                    // how the search was read, as the iPhone shows it: glass
                    // pills, people and pets with their faces, wrapping
                    let snippets = result.snippetsByAsset
                    MacPhotoBrowser(source: .search(answered), given: result.items, givenRevision: responseID,
                                    searchSnippets: snippets,
                                    header: headerView(for: result),
                                    // a person's pill opens their page
                                    pills: AnyView(QueryChips(parts: result.understood, persons: result.persons,
                                                              library: model.library, onPerson: { window.open($0) },
                                                              oneLine: true)))
                } else if failed {
                    ServerUnavailableView()
                } else {
                    ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
        }
        .task(id: query) {
            let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
            failed = false
            guard term.count >= 2 else { result = nil; return }
            let library = model.library
            let client = library.client
            if let local = model.photoIndex.preview(term, in: library) {
                publish(local, for: term)
            } else {
                result = nil
            }
            do {
                let found = try await Self.search(term, client: client)
                guard !Task.isCancelled, client.host == library.host else { return }
                publish(found, for: term)
            } catch {
                if !Task.isCancelled { failed = result == nil }
            }
        }
    }

    private func publish(_ found: PhotoClient.SearchResult, for term: String) {
        if answered != term || result?.items != found.items { responseID &+= 1 }
        answered = term
        result = found
    }

    nonisolated private static func search(_ term: String, client: PhotoClient) async throws -> PhotoClient.SearchResult {
        var found = try await client.search(term)
        try Task.checkCancellation()
        found.items = found.items.timelineOrdered()
        return found
    }

    private func headerView(for result: PhotoClient.SearchResult) -> AnyView? {
        let lead = result.leadSnippet
        guard !result.semantic || lead != nil else { return nil }
        return AnyView(
            VStack(alignment: .leading, spacing: 6) {
                if !result.semantic {
                    Label("Searching by content is unavailable right now: names, places and albums only.",
                          systemImage: "exclamationmark.triangle")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .padding(8)
                }
                if let lead {
                    SearchSnippetPill(snippet: lead.snippet, maxLines: 1)
                        .allowsHitTesting(false)
                }
            }
            .padding(.top, 52)
            .padding(.leading, 16)
        )
    }
}

/// Membership only. Resolve against the visible timeline so a local delete,
/// lock or archive cannot bring an old thumbnail back into search.
@MainActor @Observable
final class MacLibraryIndex {
    private struct Response: Decodable, Sendable {
        let people: [Person]
        let person_order: [Int64]?
        let matches: [String: [String]]?
        let screenshots: Set<String>?
    }

    private(set) var screenshotIDs = Set<String>()
    private(set) var screenshotRevision = 0
    @ObservationIgnored private var partition: (revision: Int, photos: [Asset], shots: [Asset])?

    func timeline(_ library: Library, screenshots: Bool) -> [Asset] {
        _ = screenshotRevision
        if partition?.revision != library.revision {
            var photos: [Asset] = []
            var shots: [Asset] = []
            photos.reserveCapacity(library.assets.count)
            for asset in library.assets {
                if screenshotIDs.contains(asset.id) { shots.append(asset) }
                else { photos.append(asset) }
            }
            partition = (library.revision, photos, shots)
        }
        return screenshots ? partition?.shots ?? [] : partition?.photos ?? []
    }

    private func replaceScreenshots(_ ids: Set<String>) {
        guard screenshotIDs != ids else { return }
        partition = nil
        screenshotIDs = ids
        screenshotRevision &+= 1
    }

    private(set) var ready = false
    private(set) var failed = false
    private var names: [(person: Person, words: [String])] = []
    private var memberships: [Int64: Set<String>] = [:]
    @ObservationIgnored private var recent: (id: Int64, revision: Int, items: [Asset])?
    private var lastRefresh: Date?
    private var indexedRevision: Int?
    private var generation = 0

    func clear() {
        generation &+= 1
        names = []
        recent = nil
        memberships = [:]
        partition = nil
        replaceScreenshots([])
        lastRefresh = nil
        ready = false
        failed = false
    }

    func refresh(_ library: Library, force: Bool = false) async {
        if !force, indexedRevision == library.revision, let lastRefresh,
           Date.now.timeIntervalSince(lastRefresh) < 60 { return }
        let client = library.client
        guard !client.host.isEmpty, !client.isDemo else { return }
        generation &+= 1
        let request = generation
        do {
            let response: Response = try await client.get("/people", query: [
                URLQueryItem(name: "library_index", value: "true")
            ])
            guard request == generation, library.host == client.host, !Task.isCancelled else { return }
            guard let groups = response.matches, let screenshots = response.screenshots else {
                clear()
                failed = true
                return
            }
            let people = Dictionary(response.people.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
            var byPerson: [Int64: Set<String>] = [:]
            var ranked: [(person: Person, words: [String])] = []
            for id in response.person_order ?? response.people.map(\.id) {
                guard let person = people[id], let name = person.name, let ids = groups[String(id)] else { continue }
                byPerson[id] = Set(ids)
                ranked.append((person, Self.words(name)))
            }
            names = ranked
            recent = nil
            memberships = byPerson
            replaceScreenshots(screenshots)
            lastRefresh = .now
            indexedRevision = library.revision
            ready = true
            failed = false
        } catch {
            if request == generation && !Task.isCancelled { failed = true }
        }
    }

    private static func words(_ text: String) -> [String] {
        text.folding(options: [.diacriticInsensitive, .caseInsensitive], locale: Locale(identifier: "de_DE"))
            .lowercased().replacingOccurrences(of: "ß", with: "ss")
            .replacingOccurrences(of: "ae", with: "a")
            .replacingOccurrences(of: "oe", with: "o")
            .replacingOccurrences(of: "ue", with: "u")
            .split(whereSeparator: { !$0.isLetter && !$0.isNumber }).map(String.init)
    }

    // Server order breaks ties by face count, then the owner's profile.
    private func match(_ tokens: [String]) -> Person? {
        guard !tokens.isEmpty else { return nil }
        if let exact = names.first(where: { $0.words == tokens }) { return exact.person }
        if tokens.count == 2, let full = names.first(where: {
            $0.words.count > 2 && $0.words.first == tokens.first && $0.words.last == tokens.last
        }) { return full.person }
        if let leading = names.first(where: { $0.words.starts(with: tokens) }) { return leading.person }
        guard tokens.count == 1, let word = tokens.first, word.count >= 2 else { return nil }
        if let surname = names.first(where: { $0.words.dropFirst().contains(word) }) { return surname.person }
        return names.first { $0.words.first?.hasPrefix(word) == true }?.person
    }

    func ids(for person: Int64) -> Set<String>? {
        ready ? memberships[person] : nil
    }

    func preview(_ text: String, in library: Library) -> PhotoClient.SearchResult? {
        guard ready, text.count <= 512 else { return nil }
        let words = Self.words(text)
        var people: [Person] = []
        if let person = match(words) {
            people = [person]
        } else {
            for word in words where !["and", "und"].contains(word) {
                guard let person = match([word]) else { return nil }
                if !people.contains(person) { people.append(person) }
            }
        }
        guard let first = people.first, var ids = memberships[first.id] else { return nil }
        let items: [Asset]
        if people.count == 1, let recent, recent.id == first.id, recent.revision == library.revision {
            items = recent.items
        } else {
            for person in people.dropFirst() { ids.formIntersection(memberships[person.id] ?? []) }
            let assets = library.assets
            items = ids.compactMap { library.position(of: $0) }.sorted().compactMap { assets[safe: $0] }
            if people.count == 1 { recent = (first.id, library.revision, items) }
        }
        guard !items.isEmpty else { return nil }
        let parts = people.map {
            PhotoClient.QueryPart(kind: $0.isPet ? "pet" : "person", label: $0.displayName, person: $0.id)
        }
        return PhotoClient.SearchResult(persons: people, items: items, understood: parts)
    }
}
