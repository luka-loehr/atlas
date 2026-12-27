import Foundation
import Observation

/// Only the newest request can publish. Keep the last successful listing on a
/// failed refresh, but never show results from a different query or server.
@MainActor @Observable
final class DriveLoad<Value> {
    private(set) var value: Value?
    private(set) var failed = false
    private(set) var loading = false
    @ObservationIgnored private var request = 0

    func clear() {
        request += 1
        value = nil
        failed = false
        loading = false
    }

    /// Invalidate outstanding refreshes as well as updating the visible list.
    func update(_ body: (inout Value) -> Void) {
        request += 1
        loading = false
        guard var current = value else { return }
        body(&current)
        value = current
    }

    @discardableResult
    func load(reset: Bool = false, _ fetch: () async throws -> Value) async -> Bool {
        guard !Task.isCancelled else { return false }
        if reset { clear() }
        request += 1
        let id = request
        loading = true
        failed = false
        defer { if id == request { loading = false } }
        do {
            let fresh = try await fetch()
            guard id == request, !Task.isCancelled else { return false }
            value = fresh
            return true
        } catch {
            if id == request && !Task.isCancelled { failed = true }
            return false
        }
    }
}

struct DriveCrumb: Codable, Sendable, Identifiable, Hashable {
    let id: Int
    let name: String
}

struct DriveFolder: Codable, Sendable, Identifiable, Hashable {
    let id: Int
    let name: String
    let items: Int
    let bytes: Int64

    init(id: Int, name: String, items: Int = 0, bytes: Int64 = 0) {
        self.id = id
        self.name = name
        self.items = items
        self.bytes = bytes
    }

    // search results name folders without their totals
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        items = try c.decodeIfPresent(Int.self, forKey: .items) ?? 0
        bytes = try c.decodeIfPresent(Int64.self, forKey: .bytes) ?? 0
    }
}

struct DriveFile: Codable, Sendable, Identifiable, Hashable {
    let id: Int
    let name: String
    let hash: String
    let size: Int64
    let mime: String?
    let modifiedAt: Date?
    // only present in search results: the containing folder's name and, for
    // content hits, the match context inside the file
    var folder: String? = nil
    var snippet: String? = nil

    enum CodingKeys: String, CodingKey {
        case id, name, hash, size, mime, folder, snippet
        case modifiedAt = "modified_at"
    }
}

struct DriveListing: Codable, Sendable {
    var path: [DriveCrumb] = []
    var folders: [DriveFolder] = []
    var files: [DriveFile] = []

    init(path: [DriveCrumb] = [], folders: [DriveFolder] = [], files: [DriveFile] = []) {
        self.path = path
        self.folders = folders
        self.files = files
    }

    // search responses carry no `path`
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = try c.decodeIfPresent([DriveCrumb].self, forKey: .path) ?? []
        folders = try c.decodeIfPresent([DriveFolder].self, forKey: .folders) ?? []
        files = try c.decodeIfPresent([DriveFile].self, forKey: .files) ?? []
    }
}

/// Talks to the drive endpoints of the Atlas server (same host as the photos).
struct DriveClient: Sendable {
    /// Server base URL, e.g. "http://atlas.your-tailnet.ts.net:8787".
    var host: String

    var isDemo: Bool { DemoStore.isDemoHost(host) }

    private static func makeDecoder() -> JSONDecoder {
        let d = JSONDecoder()
        d.dateDecodingStrategy = .iso8601
        return d
    }

    private func url(_ path: String, query: [URLQueryItem] = []) -> URL? {
        guard let base = URL(string: "\(host)/v1/drive\(path)") else { return nil }
        guard !query.isEmpty, var components = URLComponents(url: base, resolvingAgainstBaseURL: false) else {
            return base
        }
        components.queryItems = query
        return components.url ?? base
    }

    private func get<T: Decodable>(_ path: String, query: [URLQueryItem] = []) async throws -> T {
        guard let url = url(path, query: query) else { throw URLError(.badURL) }
        var req = URLRequest(url: url, timeoutInterval: 15)
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        AtlasAuth.apply(to: &req)
        let (data, resp) = try await URLSession.shared.data(for: req)
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else {
            throw URLError(.badServerResponse)
        }
        return try Self.makeDecoder().decode(T.self, from: data)
    }

    /// Send a JSON body; nil values are dropped (the server treats absent as root/null).
    private func send(_ method: String, _ path: String, _ body: [String: Any?] = [:]) async throws {
        guard let url = url(path) else { throw URLError(.badURL) }
        var req = URLRequest(url: url, timeoutInterval: 30)
        req.httpMethod = method
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        AtlasAuth.apply(to: &req)
        let clean = body.compactMapValues { $0 }
        req.httpBody = try JSONSerialization.data(withJSONObject: clean)
        let (_, resp) = try await URLSession.shared.data(for: req)
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else {
            throw URLError(.badServerResponse)
        }
    }

    // MARK: Reads

    func list(folder: Int?) async throws -> DriveListing {
        if isDemo { return DemoStore.shared.driveList(folder: folder) }
        return try await get("/folders/" + (folder.map(String.init) ?? "root"))
    }

    func search(_ q: String) async throws -> DriveListing {
        if isDemo { return DemoStore.shared.driveSearch(q) }
        return try await get("/search", query: [URLQueryItem(name: "q", value: q)])
    }

    func trash() async throws -> [DriveFile] {
        if isDemo { return DemoStore.shared.driveTrash() }
        let r: DriveListing = try await get("/trash")
        return r.files
    }

    // MARK: Mutations

    func createFolder(parent: Int?, name: String) async throws {
        if isDemo { DemoStore.shared.driveCreateFolder(parent: parent, name: name); return }
        try await send("POST", "/folders", ["parent_id": parent, "name": name])
    }

    func renameFolder(_ id: Int, to name: String) async throws {
        if isDemo { DemoStore.shared.driveRenameFolder(id, to: name); return }
        try await send("PATCH", "/folders/\(id)", ["name": name])
    }

    /// PERMANENT: folder + whole subtree. The UI confirms with the item count.
    func deleteFolder(_ id: Int) async throws {
        if isDemo { DemoStore.shared.driveDeleteFolder(id); return }
        try await send("DELETE", "/folders/\(id)")
    }

    func renameFile(_ id: Int, to name: String) async throws {
        if isDemo { DemoStore.shared.driveRenameFile(id, to: name); return }
        try await send("PATCH", "/files/\(id)", ["name": name])
    }

    func move(files: [Int] = [], folders: [Int] = [], to folder: Int?) async throws {
        if isDemo { try DemoStore.shared.driveMove(files: files, folders: folders, to: folder); return }
        try await send("POST", "/move", ["files": files, "folders": folders, "to": folder])
    }

    func trashFiles(_ ids: [Int]) async throws {
        if isDemo { DemoStore.shared.driveTrashFiles(ids); return }
        try await send("POST", "/trash", ["ids": ids])
    }
    func restore(_ ids: [Int]) async throws {
        if isDemo { DemoStore.shared.driveRestore(ids); return }
        try await send("POST", "/restore", ["ids": ids])
    }
    func deletePermanent(_ ids: [Int]) async throws {
        if isDemo { DemoStore.shared.driveDeletePermanent(ids); return }
        try await send("POST", "/delete", ["ids": ids])
    }
    func emptyTrash() async throws {
        if isDemo { DemoStore.shared.driveEmptyTrash(); return }
        try await send("POST", "/trash/empty")
    }

    // MARK: Upload / download

    /// Raw-body upload from a local file (no RAM spike for big files). The
    /// server hashes the bytes itself; the name travels percent-encoded so
    /// umlauts survive the latin-1 header encoding.
    func upload(file: URL, name: String, folder: Int?) async throws {
        if isDemo { return }
        guard let url = url("/files") else { throw URLError(.badURL) }
        var req = URLRequest(url: url, timeoutInterval: 3600)
        req.httpMethod = "PUT"
        req.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        let enc = name.addingPercentEncoding(withAllowedCharacters: .alphanumerics.union(.init(charactersIn: "-._"))) ?? name
        req.setValue(enc, forHTTPHeaderField: "X-Filename")
        if let folder { req.setValue("\(folder)", forHTTPHeaderField: "X-Folder-Id") }
        if let mtime = try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate {
            req.setValue("\(Int(mtime.timeIntervalSince1970))", forHTTPHeaderField: "X-Modified-At")
        }
        AtlasAuth.apply(to: &req)
        let (_, resp) = try await URLSession.shared.upload(for: req, fromFile: file)
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else {
            throw URLError(.badServerResponse)
        }
    }

    // content-addressed, immutable — safe to cache forever; the name segment
    // gives the download a real filename + content type
    func blobURL(_ f: DriveFile) -> URL? {
        let n = f.name.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed.subtracting(.init(charactersIn: "/?#"))) ?? f.name
        return url("/blobs/\(f.hash)/\(n)")
    }

    /// Sanitizes a server-provided filename so it can never traverse outside its target directory.
    static func safeFilename(_ name: String, fallback: String) -> String {
        let last = (name as NSString).lastPathComponent
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if last.isEmpty || last == "." || last == ".." || last.contains("/") || last.contains("\0") {
            return fallback
        }
        return last
    }

    /// Download into a per-hash temp dir named with the display name (QuickLook
    /// picks type + title from it). Cached by hash — a re-tap is instant.
    func download(_ f: DriveFile) async throws -> URL {
        if isDemo { return try DemoStore.shared.driveDownload(f) }
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("drive-\(f.hash)", isDirectory: true)
        let dest = dir.appendingPathComponent(Self.safeFilename(f.name, fallback: f.hash))
        if FileManager.default.fileExists(atPath: dest.path) { return dest }
        guard let url = blobURL(f) else { throw URLError(.badURL) }
        let (tmp, resp) = try await URLSession.shared.download(for: AtlasAuth.request(url, timeoutInterval: 600))
        guard let http = resp as? HTTPURLResponse, http.statusCode == 200 else {
            throw URLError(.badServerResponse)
        }
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try? FileManager.default.removeItem(at: dest)
        try FileManager.default.moveItem(at: tmp, to: dest)
        return dest
    }
}
