import Foundation
import Synchronization

// Payloads from the Atlas server.

struct Asset: Codable, Sendable, Identifiable, Hashable {
    let id: String
    let type: String
    let takenAt: Date?
    let width: Int?
    let height: Int?
    let durationS: Double?
    // optional so cached JSON without the key still decodes
    var favorite: Bool? = nil

    var isVideo: Bool { type == "video" }
    var isFavorite: Bool { favorite ?? false }

    enum CodingKeys: String, CodingKey {
        case id, type, width, height, favorite
        case takenAt = "taken_at"
        case durationS = "duration_s"
    }
}

/// An asset list as the server sends it: one array per field, index-aligned.
/// A third the size of an array of objects, and it compresses far better.
struct AssetColumns: Codable, Sendable {
    var id: [String] = []
    /// wall-clock seconds where the photo was taken, encoded as UTC; 0 = undated
    var t: [Int] = []
    var w: [Int] = []
    var h: [Int] = []
    var v: [Int] = []
    var d: [Double] = []
    var f: [Int] = []
    /// thumbhash, base64 ("" before the thumbnail exists). It changes when
    /// the thumbnail is made again, which is how the phone learns that its
    /// stored copy is stale. Nil in months cached before it was kept.
    var p: [String]?

    /// The app shows times with the device calendar, so the wall clock the
    /// server sends is turned into the instant that reads the same here: a
    /// photo taken at 18:00 in Bangkok shows 18:00, wherever the phone is.
    var assets: [Asset] {
        let count = min(id.count, t.count, w.count, h.count, v.count, d.count, f.count)
        guard count > 0 else { return [] }
        let zone = TimeZone.current
        var cachedStart = -Double.infinity
        var cachedEnd = -Double.infinity
        var cachedOffset: TimeInterval = 0
        var out: [Asset] = []
        out.reserveCapacity(count)
        for i in 0..<count {
            let raw = t[i]
            let taken: Date?
            if raw > 0 {
                let wall = TimeInterval(raw)
                // Re-query TimeZone only when stepping outside the safe interior
                // (>7200s away from any DST transition boundary) of the cached DST window.
                if wall < cachedStart || wall >= cachedEnd {
                    let probe = Date(timeIntervalSince1970: wall)
                    cachedOffset = TimeInterval(zone.secondsFromGMT(for: probe))
                    let next = zone.nextDaylightSavingTimeTransition(after: probe)?.timeIntervalSince1970 ?? .infinity
                    cachedStart = wall
                    cachedEnd = max(wall, next - 7200)
                }
                taken = Date(timeIntervalSince1970: wall - cachedOffset)
            } else {
                taken = nil
            }
            out.append(Asset(id: id[i], type: v[i] == 1 ? "video" : "photo", takenAt: taken,
                             width: w[i] > 0 ? w[i] : nil, height: h[i] > 0 ? h[i] : nil,
                             durationS: v[i] == 1 ? d[i] : nil, favorite: f[i] == 1))
        }
        return out
    }
}

struct Album: Codable, Sendable, Identifiable, Hashable {
    let id: Int
    let title: String
    let count: Int
    let cover: String?

    /// Not one of Takeout's "Trash" and "Locked Folder" rows, which show as
    /// utilities instead.
    var isUserAlbum: Bool { !SpecialAlbum.isLocked(title) && !SpecialAlbum.isTrash(title) }
}

/// Album titles that Google Takeout uses for hidden/deleted content.
enum SpecialAlbum {
    static func isLocked(_ title: String) -> Bool {
        ["Locked Folder", "Gesperrter Ordner"].contains(title)
    }
    static func isTrash(_ title: String) -> Bool {
        ["Trash", "Papierkorb", "Bin"].contains(title)
    }
}

/// Bearer-token auth for the Atlas server. The token lives in the keychain
/// (see `Session`); it is mirrored here once so the thousands of thumbnail
/// requests of a scroll do not each go to the keychain.
enum AtlasAuth {
    private static let lock = Mutex("")
    static var token: String {
        get { lock.withLock { $0 } }
        set { lock.withLock { $0 = newValue } }
    }

    /// Adds the Authorization header.
    static func apply(to req: inout URLRequest) {
        let t = token
        guard !t.isEmpty else { return }
        req.setValue("Bearer \(t)", forHTTPHeaderField: "Authorization")
    }

    /// Ready-made GET request for direct URLSession downloads.
    static func request(_ url: URL, timeoutInterval: TimeInterval = 60) -> URLRequest {
        var req = URLRequest(url: url, timeoutInterval: timeoutInterval)
        apply(to: &req)
        return req
    }

    /// AVURLAsset options carrying the header (video streaming).
    static var avAssetOptions: [String: Any] {
        let t = token
        guard !t.isEmpty else { return [:] }
        return ["AVURLAssetHTTPHeaderFieldsKey": ["Authorization": "Bearer \(t)"]]
    }
}

/// Talks to the Atlas server over the tailnet.
struct PhotoClient: Sendable {
    /// Server base URL, e.g. "http://atlas.your-tailnet.ts.net:8787".
    var host: String

    var isDemo: Bool { DemoStore.isDemoHost(host) }

    static var decoder: JSONDecoder { makeDecoder() }

    static func makeDecoder() -> JSONDecoder {
        let d = JSONDecoder()
        d.dateDecodingStrategy = .custom { decoder in
            let text = try decoder.singleValueContainer().decode(String.self)
            if let date = try? Date(text, strategy: .iso8601) { return date }
            // fractional seconds
            let style = Date.ISO8601FormatStyle(includingFractionalSeconds: true)
            if let date = try? Date(text, strategy: style) { return date }
            throw DecodingError.dataCorrupted(.init(codingPath: decoder.codingPath, debugDescription: "bad date \(text)"))
        }
        return d
    }

    func url(_ path: String, query: [URLQueryItem] = []) -> URL? {
        guard let base = URL(string: "\(host)/v1\(path)") else { return nil }
        guard !query.isEmpty, var components = URLComponents(url: base, resolvingAgainstBaseURL: false) else {
            return base
        }
        components.queryItems = query
        return components.url ?? base
    }

    func get<T: Decodable>(_ path: String, query: [URLQueryItem] = []) async throws -> T {
        guard let url = url(path, query: query) else { throw URLError(.badURL) }
        var req = URLRequest(url: url, timeoutInterval: 20)
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        AtlasAuth.apply(to: &req)
        let (data, resp) = try await URLSession.shared.data(for: req)
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else {
            throw URLError(.badServerResponse)
        }
        return try Self.makeDecoder().decode(T.self, from: data)
    }

    // MARK: Timeline (month buckets)

    /// One month of the timeline as the index names it. `etag` changes exactly
    /// when the month's content does, so an unchanged month is never fetched
    /// twice.
    struct TimelineBucket: Codable, Sendable, Equatable {
        let key: String          // "2024-07", or "undated"
        let count: Int
        let etag: String
    }

    /// Every month with its count, newest first: the full shape of the
    /// library in one small response.
    func timelineIndex() async throws -> [TimelineBucket] {
        if isDemo { return DemoStore.shared.timelineIndex() }
        struct R: Codable { let buckets: [TimelineBucket] }
        let r: R = try await get("/timeline")
        return r.buckets
    }

    /// The assets of one month, newest first.
    func timelineBucket(_ key: String) async throws -> AssetColumns {
        if isDemo { return DemoStore.shared.timelineBucket(key) }
        return try await get("/timeline/\(key)")
    }

    func albums() async throws -> [Album] {
        if isDemo { return DemoStore.shared.listAlbums() }
        struct R: Codable { let albums: [Album] }
        let r: R = try await get("/albums")
        return r.albums
    }

    private struct Collection: Codable { let assets: AssetColumns }

    func albumAssets(_ id: Int) async throws -> [Asset] {
        if isDemo { return DemoStore.shared.albumAssets(id) }
        let r: Collection = try await get("/albums/\(id)")
        return r.assets.assets
    }

    func collection(_ path: String) async throws -> [Asset] {
        if isDemo { return DemoStore.shared.collection(path) }
        let r: Collection = try await get(path)
        return r.assets.assets
    }

    /// Matched speech transcript or scene caption context returned by `/v1/search`.
    struct SearchSnippet: Equatable, Hashable, Sendable {
        enum Kind: Equatable, Hashable, Sendable {
            case transcript
            case caption
        }

        let kind: Kind
        let text: String

        var symbol: String {
            switch kind {
            case .transcript: "waveform"
            case .caption: "eye"
            }
        }

        var label: String {
            switch kind {
            case .transcript: "Spoken"
            case .caption: "Scene"
            }
        }
    }

    struct SearchResult: Sendable {
        var persons: [Person] = []
        var items: [Asset] = []
        /// false when the model worker is down and only names, places and
        /// albums were searched
        var semantic = true
        /// how the server read the query: people, pets, places, dates, text
        var understood: [QueryPart] = []
        /// Optional matched spoken transcript excerpts keyed by asset ID.
        var transcriptSnippets: [String: String] = [:]
        /// Optional matched scene caption excerpts keyed by asset ID.
        var captionSnippets: [String: String] = [:]

        /// Unified per-asset snippet map (prefers speech transcript when both exist).
        var snippetsByAsset: [String: SearchSnippet] {
            var out: [String: SearchSnippet] = [:]
            for (id, raw) in captionSnippets {
                let clean = raw.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { out[id] = SearchSnippet(kind: .caption, text: clean) }
            }
            for (id, raw) in transcriptSnippets {
                let clean = raw.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { out[id] = SearchSnippet(kind: .transcript, text: clean) }
            }
            return out
        }

        /// First matched snippet in result order, for subtle search-header context.
        var leadSnippet: (asset: Asset, snippet: SearchSnippet)? {
            let map = snippetsByAsset
            guard !map.isEmpty else { return nil }
            for asset in items {
                if let s = map[asset.id] { return (asset, s) }
            }
            return nil
        }
    }

    /// One part of a search as the server read it ("Alex" a person, "Spain"
    /// a place, "Summer 2024" a date, "beach" what the photo shows).
    struct QueryPart: Codable, Hashable, Identifiable, Sendable {
        let kind: String
        let label: String
        /// the person or pet it names
        var person: Int64?
        var id: String { kind + ":" + label }

        enum CodingKeys: String, CodingKey {
            case kind, label
            case person = "id"
        }

        var symbol: String {
            switch kind {
            case "person": "person.fill"
            case "pet": "pawprint.fill"
            case "place": "mappin.and.ellipse"
            case "album": "rectangle.stack.fill"
            case "date": "calendar"
            case "media": "video.fill"
            default: "text.magnifyingglass"
            }
        }
    }

    /// Loads the search model on the server if it went idle, so the first
    /// query does not wait for it (that takes up to ~15 s).
    func warmSearch() async {
        if isDemo { return }
        guard let url = url("/search/warm") else { return }
        var req = URLRequest(url: url, timeoutInterval: 60)
        req.httpMethod = "POST"
        AtlasAuth.apply(to: &req)
        _ = try? await URLSession.shared.data(for: req)
    }

    func search(_ q: String) async throws -> SearchResult {
        if isDemo { return DemoStore.shared.search(q) }
        struct R: Codable {
            let assets: AssetColumns
            let people: [Person]?
            let semantic: String?
            let understood: [QueryPart]?
            let transcript_snippets: [String: String]?
            let caption_snippets: [String: String]?
        }
        let r: R = try await get("/search", query: [URLQueryItem(name: "q", value: q)])
        return SearchResult(
            persons: r.people ?? [],
            items: r.assets.assets,
            semantic: r.semantic != "unavailable",
            understood: r.understood ?? [],
            transcriptSnippets: r.transcript_snippets ?? [:],
            captionSnippets: r.caption_snippets ?? [:]
        )
    }

    // content-addressed, immutable URLs — safe to cache forever
    func thumbURL(_ id: String, _ size: Int) -> URL? { url("/assets/\(id)/thumb/\(size)") }
    /// The phone grid's square JPEG tile (GridTiles).
    func tileURL(_ id: String) -> URL? { url("/assets/\(id)/tile") }
    func originalURL(_ id: String) -> URL? { url("/assets/\(id)/original") }
    /// The streaming rendition where the server made one, else the original.
    func streamURL(_ id: String) -> URL? { url("/assets/\(id)/video") }
}
