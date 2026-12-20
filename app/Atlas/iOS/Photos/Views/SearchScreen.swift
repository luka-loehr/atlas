import SwiftUI

struct SearchScreen: View {
    var library: Library
    @Binding var linkedSearch: SearchLink?
    @State private var query = ""
    @State private var result = PhotoClient.SearchResult()
    @State private var searching = false
    @State private var searchTask: Task<Void, Never>?
    /// From the library: its top people, place and this year.
    @State private var example = SearchExample.placeholder
    /// Avoids double-running when a deep link sets `query` and fires immediately.
    @State private var lastLinkedQuery: String?

    var body: some View {
        NavigationStack {
            ZStack {
                Color(.systemBackground).ignoresSafeArea()
                if query.isEmpty {
                    SearchHome(library: library) { submit($0) }
                } else if query.trimmingCharacters(in: .whitespaces).count < 2 {
                    Color.clear
                } else if result.items.isEmpty && result.persons.isEmpty {
                    if searching {
                        ProgressView()
                    } else {
                        ContentUnavailableView.search(text: query)
                    }
                } else {
                    // the library's own grid: pinch through 1/3/5/9 columns,
                    // the same tiles and prefetching, a tap opens exactly the
                    // photo under the finger, newest first
                    // the photos run under the status bar and the pills of
                    // how the search was read, which float over them
                    let snippets = result.snippetsByAsset
                    AssetGrid(library: library, assets: result.items, selection: nil,
                              onRefresh: { await run(query, immediate: true) }, underBar: true,
                              searchSnippets: snippets)
                        .overlay(alignment: .top) {
                            VStack(alignment: .leading, spacing: 6) {
                                QueryChips(parts: result.understood, persons: result.persons, library: library)
                                if let lead = result.leadSnippet {
                                    SearchSnippetPill(snippet: lead.snippet, maxLines: 1)
                                        .padding(.horizontal, 12)
                                        .allowsHitTesting(false)
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                }
            }
            .navigationTitle("Search")
            // the people, right above the search field, until a letter is typed
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if query.isEmpty {
                    SearchPeopleBar(library: library) { submit($0) }
                        .transition(.opacity.combined(with: .move(edge: .bottom)))
                }
            }
            .animation(.smooth(duration: 0.25), value: query.isEmpty)
            .navigationDestination(for: Person.self) { p in
                PersonDetailScreen(library: library, person: p)
            }
        }
        .searchable(text: $query, prompt: example)
        // the model unloads after ten idle minutes: load it while the
        // query is being typed, not after it was sent
        .task {
            #if targetEnvironment(simulator)
            // ATLAS_QUERY=... opens a simulator with that search (with ATLAS_TAB=search)
            if let q = ProcessInfo.processInfo.environment["ATLAS_QUERY"], query.isEmpty { query = q }
            #endif
            #if targetEnvironment(simulator)
            // ATLAS_PICK=... chooses that card 5 s after launch, as a tap would
            if let pick = ProcessInfo.processInfo.environment["ATLAS_PICK"] {
                Task { try? await Task.sleep(for: .seconds(5)); submit(pick) }
            }
            #endif
            example = await SearchExample.make(client: library.client)
            await library.client.warmSearch()
        }
        .onChange(of: query) { old, q in
            if let linked = lastLinkedQuery, linked == q {
                lastLinkedQuery = nil
                return
            }
            if old.isEmpty, !q.isEmpty { Task { await library.client.warmSearch() } }
            searchTask?.cancel()
            searchTask = Task { await run(q) }
        }
        .onDisappear {
            searchTask?.cancel()
            searchTask = nil
        }
        .task(id: linkedSearch) {
            guard let pending = linkedSearch else { return }
            linkedSearch = nil
            let term = pending.query.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !term.isEmpty else { return }
            lastLinkedQuery = term
            query = term
            UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
            // Cold launch: wait briefly for RootView to attach library.host before searching
            for _ in 0..<50 where library.host.isEmpty {
                try? await Task.sleep(for: .milliseconds(100))
            }
            searchTask?.cancel()
            await run(term, immediate: true)
            if lastLinkedQuery == term { lastLinkedQuery = nil }
        }
    }

    /// A card or a pill was chosen: searched for at once, as if typed and
    /// sent with the keyboard's search key (the keyboard goes down).
    private func submit(_ term: String) {
        query = term
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }

    private func run(_ q: String, immediate: Bool = false) async {
        let term = q.trimmingCharacters(in: .whitespaces)
        guard term.count >= 2 else { result = PhotoClient.SearchResult(); searching = false; return }
        searching = true
        if !immediate {
            try? await Task.sleep(for: .milliseconds(220))   // debounce
            guard !Task.isCancelled, term == query.trimmingCharacters(in: .whitespaces) else { return }
        }
        do {
            let found = try await library.client.search(term)
            guard !Task.isCancelled, term == query.trimmingCharacters(in: .whitespaces) else { return }
            result = found
            searching = false
        } catch is CancellationError {
        } catch {
            guard !Task.isCancelled, term == query.trimmingCharacters(in: .whitespaces) else { return }
            result = PhotoClient.SearchResult()
            searching = false
        }
    }

}
