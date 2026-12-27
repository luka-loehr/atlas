import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
#if os(iOS)
import UIKit
#else
import AppKit
#endif

/// Metadata for a simulated S3-compatible bucket exposed in Demo Mode.
struct DemoS3Bucket: Identifiable, Hashable, Sendable {
    let id: String
    let region: String
    let endpoint: String
    let objects: Int
    let bytes: Int64
    let storageClass: String
    let versioning: Bool
    let driveFolderID: Int
}

/// Platform-neutral place summary for Demo Mode (mapped to `PlaceSummary` on iOS).
struct DemoPlace: Identifiable, Hashable, Sendable {
    let id: Int64
    let name: String
    let region: String
    let country: String
    let photos: Int
    let cover: String
    let lat: Double
    let lon: Double
}

/// Offline, in-memory dataset powering App Store Demo Mode on iOS, iPadOS, and macOS.
/// Never touches real server credentials, Keychain, UserDefaults, or on-disk caches.
final class DemoStore: @unchecked Sendable {
    static let shared = DemoStore()

    static let host = "atlas-demo://local"
    static let idPrefix = "demo-"

    static func isDemoHost(_ host: String) -> Bool { host == Self.host }
    static func isDemoID(_ id: String) -> Bool { id.hasPrefix(idPrefix) }
    static func isDemoURL(_ url: URL) -> Bool { url.scheme == "atlas-demo" }

    static var serverInfo: Session.ServerInfo {
        Session.ServerInfo(
            name: "atlas",
            version: "0.8.0",
            hostname: "atlas-demo",
            timezone: TimeZone.current.identifier
        )
    }

    // MARK: - Internal records

    enum SceneStyle: Sendable {
        case coastSunset(hueShift: Double)
        case alpineDawn(snow: Bool)
        case auroraNight
        case kyotoAutumn
        case pastelCity
        case lakeTwilight
        case forestMist
        case desertStars
        case cafeMorning
        case goldenRetriever
        case greenhouse
        case portraitWarm(accent: Double)
    }

    struct DemoPhoto: Sendable {
        let id: String
        let title: String
        let filename: String
        let monthKey: String
        let takenAt: Date
        let width: Int
        let height: Int
        let isVideo: Bool
        let durationS: Double?
        var favorite: Bool
        var archived: Bool = false
        var trashed: Bool = false
        var locked: Bool = false
        let camera: String
        let lens: String
        let iso: Int
        let fNumber: Double
        let exposureTime: String
        let focalLen: Double
        let sizeBytes: Int64
        let lat: Double
        let lon: Double
        let placeID: Int64
        let placeName: String
        let region: String
        let country: String
        let people: [Int64]
        let tags: [String]
        let ocrText: String?
        let scene: SceneStyle

        var asset: Asset {
            Asset(
                id: id,
                type: isVideo ? "video" : "photo",
                takenAt: takenAt,
                width: width,
                height: height,
                durationS: durationS,
                favorite: favorite
            )
        }
    }

    private struct MutableAlbum {
        let id: Int
        var title: String
        var assetIDs: [String]
    }

    private struct MutableDriveFolder {
        let id: Int
        var parentID: Int?
        var name: String
    }

    private struct MutableDriveFile {
        let id: Int
        var folderID: Int?
        var name: String
        let hash: String
        let size: Int64
        let mime: String
        let modifiedAt: Date
        var trashed: Bool
        let content: String
    }

    private let lock = NSLock()
    private var photos: [DemoPhoto] = []
    private var albums: [MutableAlbum] = []
    private var peopleList: [Person] = []
    private var hiddenPeople: Set<Int64> = []
    private var driveFolders: [MutableDriveFolder] = []
    private var driveFiles: [MutableDriveFile] = []
    private var sharesList: [Share] = []
    private var nextAlbumID = 100
    private var nextFolderID = 500

    let s3Buckets: [DemoS3Bucket] = [
        DemoS3Bucket(
            id: "atlas-photos-backup",
            region: "us-local-1",
            endpoint: "https://s3.atlas-demo.local",
            objects: 14_820,
            bytes: 184_500_000_000,
            storageClass: "Standard",
            versioning: true,
            driveFolderID: 41
        ),
        DemoS3Bucket(
            id: "atlas-media-archive",
            region: "us-local-1",
            endpoint: "https://s3.atlas-demo.local",
            objects: 3_412,
            bytes: 612_000_000_000,
            storageClass: "Infrequent Access",
            versioning: true,
            driveFolderID: 42
        ),
        DemoS3Bucket(
            id: "homelab-snapshots",
            region: "us-local-1",
            endpoint: "https://s3.atlas-demo.local",
            objects: 186,
            bytes: 47_200_000_000,
            storageClass: "Archive",
            versioning: false,
            driveFolderID: 43
        ),
    ]

    private init() {
        reset()
    }

    /// Restores the demo library, albums, Drive files, S3 buckets, and shares to their initial state.
    func reset() {
        lock.withLock {
            photos = Self.makePhotos()
            albums = Self.makeAlbums()
            peopleList = Self.makePeople()
            hiddenPeople = []
            driveFolders = Self.makeDriveFolders()
            driveFiles = Self.makeDriveFiles()
            sharesList = Self.makeShares()
            nextAlbumID = 100
            nextFolderID = 500
        }
    }

    // MARK: - Photos & Timeline

    func photo(id: String) -> DemoPhoto? {
        lock.withLock { photos.first { $0.id == id } }
    }

    func timelineIndex() -> [PhotoClient.TimelineBucket] {
        lock.withLock {
            let visible = photos.filter { !$0.archived && !$0.trashed && !$0.locked }
            let grouped = Dictionary(grouping: visible, by: \.monthKey)
            return grouped.keys.sorted(by: >).map { key in
                let count = grouped[key]?.count ?? 0
                return PhotoClient.TimelineBucket(key: key, count: count, etag: "demo-\(key)-\(count)")
            }
        }
    }

    func timelineBucket(_ key: String) -> AssetColumns {
        lock.withLock {
            let items = photos
                .filter { !$0.archived && !$0.trashed && !$0.locked && $0.monthKey == key }
                .sorted { $0.takenAt > $1.takenAt }
            return Self.columns(from: items)
        }
    }

    private static func columns(from items: [DemoPhoto]) -> AssetColumns {
        let zone = TimeZone.current
        var cols = AssetColumns()
        for item in items {
            let wall = Int(item.takenAt.timeIntervalSince1970) + zone.secondsFromGMT(for: item.takenAt)
            cols.id.append(item.id)
            cols.t.append(wall)
            cols.w.append(item.width)
            cols.h.append(item.height)
            cols.v.append(item.isVideo ? 1 : 0)
            cols.d.append(item.durationS ?? 0)
            cols.f.append(item.favorite ? 1 : 0)
        }
        cols.p = Array(repeating: "demo", count: items.count)
        return cols
    }

    func collection(_ path: String) -> [Asset] {
        lock.withLock {
            if path == "/library/favorites" {
                return photos.filter { $0.favorite && !$0.trashed && !$0.locked }.sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path == "/library/videos" {
                return photos.filter { $0.isVideo && !$0.trashed && !$0.locked }.sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path == "/library/archive" {
                return photos.filter { $0.archived && !$0.trashed }.sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path == "/library/trash" {
                return photos.filter { $0.trashed }.sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path == "/library/locked" {
                return photos.filter { $0.locked && !$0.trashed }.sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path.hasPrefix("/people/"), let id = Int64(path.dropFirst("/people/".count)) {
                return photos.filter { $0.people.contains(id) && !$0.trashed && !$0.locked }
                    .sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            if path.hasPrefix("/places/"), let id = Int64(path.dropFirst("/places/".count)) {
                return photos.filter { $0.placeID == id && !$0.trashed && !$0.locked }
                    .sorted { $0.takenAt < $1.takenAt }.map(\.asset)
            }
            return []
        }
    }

    func assetInfo(_ id: String) -> AssetInfo? {
        lock.withLock {
            guard let p = photos.first(where: { $0.id == id }) else { return nil }
            let faces: [AssetFace] = p.people.compactMap { pid in
                guard !hiddenPeople.contains(pid), let person = peopleList.first(where: { $0.id == pid }) else { return nil }
                return AssetFace(face: person.coverFace ?? pid, person: person.id, name: person.name, kind: person.kind)
            }
            return AssetInfo(
                id: p.id,
                takenAt: p.takenAt,
                origName: p.filename,
                camera: p.camera,
                width: p.width,
                height: p.height,
                sizeBytes: p.sizeBytes,
                lat: p.lat,
                lon: p.lon,
                place: "\(p.placeName), \(p.region)",
                favorite: p.favorite,
                durationS: p.durationS,
                exif: AssetInfo.ExifBits(
                    iso: p.iso,
                    fNumber: p.fNumber,
                    exposureTime: p.exposureTime,
                    focalLen: p.focalLen,
                    lens: p.lens
                ),
                people: faces,
                text: p.ocrText
            )
        }
    }

    // MARK: - Albums

    func listAlbums() -> [Album] {
        lock.withLock {
            let activeIDs = Set(photos.filter { !$0.trashed && !$0.locked }.map(\.id))
            return albums.map { alb in
                let valid = alb.assetIDs.filter { activeIDs.contains($0) }
                return Album(id: alb.id, title: alb.title, count: valid.count, cover: valid.first)
            }
        }
    }

    func albumAssets(_ id: Int) -> [Asset] {
        lock.withLock {
            guard let alb = albums.first(where: { $0.id == id }) else { return [] }
            let byID = Dictionary(uniqueKeysWithValues: photos.filter { !$0.trashed && !$0.locked }.map { ($0.id, $0) })
            return alb.assetIDs.compactMap { byID[$0]?.asset }
        }
    }

    func createAlbum(_ title: String) -> Album {
        lock.withLock {
            if let existing = albums.first(where: { $0.title.caseInsensitiveCompare(title) == .orderedSame }) {
                return Album(id: existing.id, title: existing.title, count: existing.assetIDs.count, cover: existing.assetIDs.first)
            }
            let id = nextAlbumID
            nextAlbumID += 1
            albums.append(MutableAlbum(id: id, title: title, assetIDs: []))
            return Album(id: id, title: title, count: 0, cover: nil)
        }
    }

    func renameAlbum(_ id: Int, to title: String) {
        lock.withLock {
            guard let idx = albums.firstIndex(where: { $0.id == id }) else { return }
            albums[idx].title = title
        }
    }

    func deleteAlbum(_ id: Int) {
        lock.withLock { albums.removeAll { $0.id == id } }
    }

    func addToAlbum(_ id: Int, _ ids: [String]) {
        lock.withLock {
            guard let idx = albums.firstIndex(where: { $0.id == id }) else { return }
            for assetID in ids where !albums[idx].assetIDs.contains(assetID) {
                albums[idx].assetIDs.append(assetID)
            }
        }
    }

    func removeFromAlbum(_ id: Int, _ ids: [String]) {
        lock.withLock {
            guard let idx = albums.firstIndex(where: { $0.id == id }) else { return }
            let drop = Set(ids)
            albums[idx].assetIDs.removeAll { drop.contains($0) }
        }
    }

    // MARK: - Asset Mutations

    func setFavorite(_ ids: [String], _ value: Bool) {
        let set = Set(ids)
        lock.withLock {
            for i in photos.indices where set.contains(photos[i].id) { photos[i].favorite = value }
        }
    }

    func setArchive(_ ids: [String], _ value: Bool) {
        let set = Set(ids)
        lock.withLock {
            for i in photos.indices where set.contains(photos[i].id) { photos[i].archived = value }
        }
    }

    func trashAssets(_ ids: [String]) {
        let set = Set(ids)
        lock.withLock {
            for i in photos.indices where set.contains(photos[i].id) { photos[i].trashed = true }
        }
    }

    func restoreAssets(_ ids: [String]) {
        let set = Set(ids)
        lock.withLock {
            for i in photos.indices where set.contains(photos[i].id) {
                photos[i].trashed = false
                photos[i].archived = false
                photos[i].locked = false
            }
        }
    }

    func setLocked(_ ids: [String], _ value: Bool) {
        let set = Set(ids)
        lock.withLock {
            for i in photos.indices where set.contains(photos[i].id) { photos[i].locked = value }
        }
    }

    func deletePermanent(_ ids: [String]) {
        let set = Set(ids)
        lock.withLock {
            photos.removeAll { set.contains($0.id) }
            for i in albums.indices { albums[i].assetIDs.removeAll { set.contains($0) } }
        }
    }

    func emptyPhotoTrash() {
        lock.withLock {
            let trashed = Set(photos.filter(\.trashed).map(\.id))
            photos.removeAll(where: \.trashed)
            for i in albums.indices { albums[i].assetIDs.removeAll { trashed.contains($0) } }
        }
    }

    // MARK: - People & Places

    func persons(hidden: Bool) -> [Person] {
        lock.withLock {
            peopleList.filter { hidden ? hiddenPeople.contains($0.id) : !hiddenPeople.contains($0.id) }
        }
    }

    func renamePerson(_ id: Int64, name: String) {
        lock.withLock {
            guard let idx = peopleList.firstIndex(where: { $0.id == id }) else { return }
            peopleList[idx].name = name
        }
    }

    func setPersonHidden(_ id: Int64, _ hidden: Bool) {
        lock.withLock {
            if hidden { hiddenPeople.insert(id) } else { hiddenPeople.remove(id) }
        }
    }

    func places() -> [DemoPlace] {
        lock.withLock {
            let visible = photos.filter { !$0.trashed && !$0.locked }
            let grouped = Dictionary(grouping: visible, by: \.placeID)
            return grouped.values.compactMap { list -> DemoPlace? in
                guard let first = list.first else { return nil }
                return DemoPlace(
                    id: first.placeID,
                    name: first.placeName,
                    region: first.region,
                    country: first.country,
                    photos: list.count,
                    cover: first.id,
                    lat: first.lat,
                    lon: first.lon
                )
            }.sorted { $0.photos > $1.photos }
        }
    }

    func covers() -> (places: [String: String], countries: [String: String], years: [String: String]) {
        lock.withLock {
            let visible = photos.filter { !$0.trashed && !$0.locked }
            var placeCovers: [String: String] = [:]
            var countryCovers: [String: String] = [:]
            var yearCovers: [String: String] = [:]
            for p in visible {
                let pid = String(p.placeID)
                if placeCovers[pid] == nil || p.favorite { placeCovers[pid] = p.id }
                if countryCovers[p.country] == nil || p.favorite { countryCovers[p.country] = p.id }
                let yr = String(p.monthKey.prefix(4))
                if yearCovers[yr] == nil || p.favorite { yearCovers[yr] = p.id }
            }
            return (placeCovers, countryCovers, yearCovers)
        }
    }

    // MARK: - Semantic Search

    func search(_ rawQuery: String) -> PhotoClient.SearchResult {
        let query = rawQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return PhotoClient.SearchResult() }
        let lower = query.lowercased()
        let tokens = lower.split { !$0.isLetter && !$0.isNumber }.map(String.init)

        return lock.withLock {
            let visible = photos.filter { !$0.trashed && !$0.locked }
            var understood: [PhotoClient.QueryPart] = []
            var matchedPeople: [Person] = []
            var personIDs: Set<Int64> = []
            var matchedPlaces: Set<String> = []
            var matchedYears: Set<String> = []
            var wantsVideo = false
            var semanticTerms: [String] = []

            for person in peopleList where !hiddenPeople.contains(person.id) {
                if let name = person.name?.lowercased(), lower.contains(name) {
                    matchedPeople.append(person)
                    personIDs.insert(person.id)
                    understood.append(PhotoClient.QueryPart(
                        kind: person.isPet ? "pet" : "person",
                        label: person.displayName,
                        person: person.id
                    ))
                }
            }

            let placeAliases: [(match: String, label: String, key: String)] = [
                ("big sur", "Big Sur", "big sur"),
                ("california", "California", "california"),
                ("kyoto", "Kyoto", "kyoto"),
                ("japan", "Japan", "jp"),
                ("dolomites", "Dolomites", "dolomites"),
                ("italy", "Italy", "it"),
                ("reykjavik", "Reykjavik", "reykjavik"),
                ("iceland", "Iceland", "is"),
                ("lisbon", "Lisbon", "lisbon"),
                ("portugal", "Portugal", "pt"),
                ("zurich", "Zurich", "zurich"),
                ("switzerland", "Switzerland", "ch"),
            ]
            for alias in placeAliases where lower.contains(alias.match) {
                if !matchedPlaces.contains(alias.key) {
                    matchedPlaces.insert(alias.key)
                    understood.append(PhotoClient.QueryPart(kind: "place", label: alias.label, person: nil))
                }
            }

            for year in ["2024", "2025", "2026"] where tokens.contains(year) {
                matchedYears.insert(year)
                understood.append(PhotoClient.QueryPart(kind: "date", label: year, person: nil))
            }

            if tokens.contains("video") || tokens.contains("videos") {
                wantsVideo = true
                understood.append(PhotoClient.QueryPart(kind: "media", label: "Videos", person: nil))
            }

            let consumed = Set(
                matchedPeople.compactMap { $0.name?.lowercased() }
                + placeAliases.filter { lower.contains($0.match) }.flatMap { $0.match.split(separator: " ").map(String.init) }
                + Array(matchedYears)
                + ["video", "videos", "and", "in", "at", "the", "of", "with"]
            )
            for tok in tokens where !consumed.contains(tok) && tok.count >= 2 {
                semanticTerms.append(tok)
            }
            if !semanticTerms.isEmpty {
                understood.append(PhotoClient.QueryPart(kind: "text", label: semanticTerms.joined(separator: " "), person: nil))
            }

            var scored: [(DemoPhoto, Int)] = []
            for p in visible {
                var score = 0
                if !personIDs.isEmpty {
                    let overlap = personIDs.intersection(p.people)
                    if overlap.isEmpty { continue }
                    score += overlap.count * 40
                }
                if !matchedPlaces.isEmpty {
                    let hay = "\(p.placeName) \(p.region) \(p.country)".lowercased()
                    if !matchedPlaces.contains(where: { hay.contains($0) }) { continue }
                    score += 35
                }
                if !matchedYears.isEmpty {
                    let yr = String(p.monthKey.prefix(4))
                    if !matchedYears.contains(yr) { continue }
                    score += 25
                }
                if wantsVideo {
                    if !p.isVideo { continue }
                    score += 25
                }
                if !semanticTerms.isEmpty {
                    let corpus = ([p.title, p.placeName, p.region, p.camera, p.ocrText ?? ""] + p.tags)
                        .joined(separator: " ").lowercased()
                    var hits = 0
                    for term in semanticTerms {
                        if corpus.contains(term) { hits += 1 }
                    }
                    if hits == 0 { continue }
                    score += hits * 30
                }
                if score > 0 {
                    if p.favorite { score += 5 }
                    scored.append((p, score))
                }
            }

            scored.sort { a, b in a.1 != b.1 ? a.1 > b.1 : a.0.takenAt > b.0.takenAt }
            var captionSnippets: [String: String] = [:]
            var transcriptSnippets: [String: String] = [:]
            if !semanticTerms.isEmpty {
                for (p, _) in scored.prefix(8) {
                    if p.isVideo {
                        transcriptSnippets[p.id] = p.ocrText ?? p.title
                    } else if let text = p.ocrText, !text.isEmpty {
                        captionSnippets[p.id] = text.replacingOccurrences(of: "\n", with: " ")
                    } else {
                        captionSnippets[p.id] = "\(p.title) — \(p.placeName)"
                    }
                }
            }
            return PhotoClient.SearchResult(
                persons: matchedPeople,
                items: scored.map(\.0.asset),
                semantic: true,
                understood: understood,
                transcriptSnippets: transcriptSnippets,
                captionSnippets: captionSnippets
            )
        }
    }

    // MARK: - Shares

    func listShares() -> [Share] {
        lock.withLock { sharesList }
    }

    func share(_ id: String) -> Share? {
        lock.withLock { sharesList.first { $0.id == id } }
    }

    func createShare(title: String, ids: [String]?, album: Int?, days: Int, allowDownload: Bool,
                     password: String?, showCover: Bool) -> Share {
        lock.withLock {
            if let album, let existing = sharesList.first(where: { $0.albumID == album }) {
                return existing
            }
            let cover: String?
            let count: Int
            if let album, let alb = albums.first(where: { $0.id == album }) {
                cover = alb.assetIDs.first
                count = alb.assetIDs.count
            } else {
                cover = ids?.first
                count = ids?.count ?? 0
            }
            let slug = "demo-\(Int.random(in: 1000...9999))"
            let now = Date()
            let share = Share(
                id: slug,
                title: title.isEmpty ? "Shared Photos" : title,
                url: URL(string: "https://share.atlas-demo.local/s/\(slug)")!,
                createdAt: now,
                expiresAt: now.addingTimeInterval(TimeInterval(days) * 86400),
                state: .ready,
                doneBytes: Int64(max(count, 1)) * 3_400_000,
                totalBytes: Int64(max(count, 1)) * 3_400_000,
                count: count,
                cover: cover,
                albumID: album,
                allowDownload: allowDownload,
                hasPassword: !(password ?? "").isEmpty,
                showCover: showCover,
                error: nil,
                password: (password ?? "").isEmpty ? nil : password,
                live: true
            )
            sharesList.insert(share, at: 0)
            return share
        }
    }

    func setShareCoverPreview(_ id: String, showCover: Bool) -> Share? {
        lock.withLock {
            guard let idx = sharesList.firstIndex(where: { $0.id == id }) else { return nil }
            sharesList[idx].showCover = showCover
            return sharesList[idx]
        }
    }

    func stopSharing(_ id: String) {
        lock.withLock { sharesList.removeAll { $0.id == id } }
    }

    // MARK: - Drive & S3 Buckets

    func driveList(folder: Int?) -> DriveListing {
        lock.withLock {
            var crumbs: [DriveCrumb] = []
            var cursor = folder
            while let current = cursor, let f = driveFolders.first(where: { $0.id == current }) {
                crumbs.insert(DriveCrumb(id: f.id, name: f.name), at: 0)
                cursor = f.parentID
            }
            let subFolders = driveFolders
                .filter { $0.parentID == folder }
                .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
                .map { f in
                    let stats = subtreeStats(folderID: f.id)
                    return DriveFolder(id: f.id, name: f.name, items: stats.count, bytes: stats.bytes)
                }
            let files = driveFiles
                .filter { !$0.trashed && $0.folderID == folder }
                .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
                .map { Self.makeDriveFile($0) }
            return DriveListing(path: crumbs, folders: subFolders, files: files)
        }
    }

    func driveSearch(_ q: String) -> DriveListing {
        let needle = q.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return DriveListing() }
        return lock.withLock {
            let folderMap = Dictionary(uniqueKeysWithValues: driveFolders.map { ($0.id, $0.name) })
            let matchedFolders = driveFolders
                .filter { $0.name.lowercased().contains(needle) }
                .map { f -> DriveFolder in
                    let stats = subtreeStats(folderID: f.id)
                    return DriveFolder(id: f.id, name: f.name, items: stats.count, bytes: stats.bytes)
                }
            let matchedFiles: [DriveFile] = driveFiles.compactMap { f in
                guard !f.trashed else { return nil }
                let nameHit = f.name.lowercased().contains(needle)
                let contentHit = f.content.lowercased().contains(needle)
                guard nameHit || contentHit else { return nil }
                var out = Self.makeDriveFile(f)
                out.folder = f.folderID.flatMap { folderMap[$0] } ?? "Files"
                if contentHit {
                    let lines = f.content.components(separatedBy: .newlines)
                    out.snippet = lines.first { $0.lowercased().contains(needle) } ?? String(f.content.prefix(120))
                }
                return out
            }
            return DriveListing(path: [], folders: matchedFolders, files: matchedFiles)
        }
    }

    func driveTrash() -> [DriveFile] {
        lock.withLock {
            driveFiles.filter(\.trashed).map { Self.makeDriveFile($0) }
        }
    }

    func driveCreateFolder(parent: Int?, name: String) {
        lock.withLock {
            let id = nextFolderID
            nextFolderID += 1
            driveFolders.append(MutableDriveFolder(id: id, parentID: parent, name: name))
        }
    }

    func driveRenameFolder(_ id: Int, to name: String) {
        lock.withLock {
            guard let idx = driveFolders.firstIndex(where: { $0.id == id }) else { return }
            driveFolders[idx].name = name
        }
    }

    func driveDeleteFolder(_ id: Int) {
        lock.withLock {
            var toDelete: Set<Int> = [id]
            var changed = true
            while changed {
                changed = false
                for f in driveFolders where !toDelete.contains(f.id) {
                    if let p = f.parentID, toDelete.contains(p) {
                        toDelete.insert(f.id)
                        changed = true
                    }
                }
            }
            driveFolders.removeAll { toDelete.contains($0.id) }
            driveFiles.removeAll { $0.folderID.map { toDelete.contains($0) } ?? false }
        }
    }

    func driveRenameFile(_ id: Int, to name: String) {
        lock.withLock {
            guard let idx = driveFiles.firstIndex(where: { $0.id == id }) else { return }
            driveFiles[idx].name = name
        }
    }

    func driveMove(files: [Int], folders: [Int], to target: Int?) throws {
        enum MoveError: Error { case invalidDestination }
        let fileSet = Set(files)
        let folderSet = Set(folders)
        try lock.withLock {
            // The picker can be stale. Check the entire destination path
            // before changing any part of a mixed selection.
            let byID = Dictionary(uniqueKeysWithValues: driveFolders.map { ($0.id, $0) })
            var blocked = folderSet
            var cursor = target
            while let id = cursor {
                guard blocked.insert(id).inserted, let folder = byID[id] else {
                    throw MoveError.invalidDestination
                }
                cursor = folder.parentID
            }
            for i in driveFiles.indices where fileSet.contains(driveFiles[i].id) {
                driveFiles[i].folderID = target
            }
            for i in driveFolders.indices where folderSet.contains(driveFolders[i].id) {
                driveFolders[i].parentID = target
            }
        }
    }

    func driveTrashFiles(_ ids: [Int]) {
        let set = Set(ids)
        lock.withLock {
            for i in driveFiles.indices where set.contains(driveFiles[i].id) { driveFiles[i].trashed = true }
        }
    }

    func driveRestore(_ ids: [Int]) {
        let set = Set(ids)
        lock.withLock {
            for i in driveFiles.indices where set.contains(driveFiles[i].id) { driveFiles[i].trashed = false }
        }
    }

    func driveDeletePermanent(_ ids: [Int]) {
        let set = Set(ids)
        lock.withLock { driveFiles.removeAll { set.contains($0.id) } }
    }

    func driveEmptyTrash() {
        lock.withLock { driveFiles.removeAll(where: \.trashed) }
    }

    func driveDownload(_ file: DriveFile) throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("atlas-demo-drive-\(file.hash)", isDirectory: true)
        let dest = dir.appendingPathComponent(DriveClient.safeFilename(file.name, fallback: file.hash))
        if FileManager.default.fileExists(atPath: dest.path) { return dest }
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let body: String = lock.withLock {
            driveFiles.first(where: { $0.id == file.id })?.content
                ?? "Atlas Demo File: \(file.name)\nSize: \(file.size.fileSize)\n"
        }
        try Data(body.utf8).write(to: dest, options: .atomic)
        return dest
    }

    private func subtreeStats(folderID: Int) -> (count: Int, bytes: Int64) {
        var count = 0
        var bytes: Int64 = 0
        for f in driveFiles where !f.trashed && f.folderID == folderID {
            count += 1
            bytes += f.size
        }
        for sub in driveFolders where sub.parentID == folderID {
            let child = subtreeStats(folderID: sub.id)
            count += child.count
            bytes += child.bytes
        }
        return (count, bytes)
    }

    private static func makeDriveFile(_ f: MutableDriveFile) -> DriveFile {
        DriveFile(id: f.id, name: f.name, hash: f.hash, size: f.size, mime: f.mime, modifiedAt: f.modifiedAt)
    }

    // MARK: - Demo Server Telemetry

    static func systemSnapshot() -> SystemSnapshot {
        SystemSnapshot(
            hostname: "atlas-demo",
            version: "0.8.0",
            os: "Ubuntu 24.04.2 LTS",
            kernel: "6.8.0-55-generic",
            uptime_s: 14 * 86400 + 6 * 3600 + 42 * 60,
            load: [0.42, 0.38, 0.31],
            cpu: SystemSnapshot.CPU(model: "AMD Ryzen 7 7700", cores: 16),
            mem_total_gb: 64,
            gpu: SystemSnapshot.GPU(name: "NVIDIA GeForce RTX 4060 Ti", mem_total_mb: 16_384),
            disks: [
                SystemSnapshot.Disk(mount: "/", used: 312_000_000_000, total: 2_000_000_000_000),
                SystemSnapshot.Disk(mount: "/srv/bulk", used: 4_820_000_000_000, total: 16_000_000_000_000),
            ]
        )
    }

    static func serviceReport() -> ServiceReport {
        ServiceReport(
            units: [
                ServiceReport.Unit(unit: "atlas-server", role: "API and processing", state: "active", memory: 412_000_000),
                ServiceReport.Unit(unit: "atlas-ml", role: "Search, faces, pets and text", state: "active", memory: 2_840_000_000),
                ServiceReport.Unit(unit: "atlas-s3", role: "S3-compatible object buckets", state: "active", memory: 196_000_000),
            ],
            database: ServiceReport.Database(version: "16.6", bytes: 1_840_000_000),
            ml: ServiceReport.Model(embedder: "loaded", vision: true, faces: true),
            vectors: 24,
            queue: [
                "thumb": ["done": 24, "pending": 0, "running": 0],
                "meta": ["done": 24, "pending": 0, "running": 0],
                "geocode": ["done": 24, "pending": 0, "running": 0],
                "embed": ["done": 24, "pending": 0, "running": 0],
                "faces": ["done": 24, "pending": 0, "running": 0],
                "preview": ["done": 2, "pending": 0, "running": 0],
                "drive_text": ["done": 17, "pending": 0, "running": 0],
            ],
            failed: []
        )
    }

    static func driveReport() -> DriveReport {
        DriveReport(drives: [
            DriveReport.Drive(
                name: "nvme0n1",
                model: "Samsung 990 PRO 2TB",
                kind: "ssd",
                transport: "nvme",
                size: 2_000_000_000_000,
                mounts: [DriveReport.Drive.Mount(mount: "/", size: 2_000_000_000_000, used: 312_000_000_000)],
                health: DriveReport.Drive.Health(
                    asleep: false, passed: true, temperature: 36, hours: 3_420,
                    rpm: nil, wear: 2, spare: 100, written: 14_200_000_000_000,
                    media_errors: 0, reallocated: 0, pending: 0, uncorrectable: 0
                )
            ),
            DriveReport.Drive(
                name: "sda",
                model: "Seagate Exos X18 16TB",
                kind: "hdd",
                transport: "sata",
                size: 16_000_000_000_000,
                mounts: [DriveReport.Drive.Mount(mount: "/srv/bulk", size: 16_000_000_000_000, used: 4_820_000_000_000)],
                health: DriveReport.Drive.Health(
                    asleep: false, passed: true, temperature: 34, hours: 6_180,
                    rpm: 7200, wear: nil, spare: nil, written: nil,
                    media_errors: 0, reallocated: 0, pending: 0, uncorrectable: 0
                )
            ),
        ])
    }

    static func metricSample(at time: Date, rxAccum: Double, txAccum: Double) -> MetricSample {
        let t = time.timeIntervalSince1970
        let cpu = 14.0 + 7.5 * sin(t * 0.35) + 3.0 * cos(t * 0.9)
        let gpu = 18.0 + 9.0 * sin(t * 0.22 + 1.1)
        let memPct = 36.0 + 1.2 * sin(t * 0.15)
        return MetricSample(
            ts: t * 1000.0,
            cpu: max(4, min(95, cpu)),
            mem: memPct,
            mem_gb: 64.0 * memPct / 100.0,
            gpu: max(4, min(95, gpu)),
            gpu_mem_mb: 3_480 + 140 * sin(t * 0.25),
            rx: rxAccum,
            tx: txAccum,
            cpu_temp: 44 + 2 * sin(t * 0.2),
            gpu_temp: 41 + 1.5 * cos(t * 0.18),
            cpu_w: 22 + 4 * sin(t * 0.35),
            gpu_w: 28 + 6 * sin(t * 0.22),
            system_w: 68 + 9 * sin(t * 0.28)
        )
    }

    // MARK: - Seed Data Builders

    private static func date(_ year: Int, _ month: Int, _ day: Int, _ hour: Int, _ minute: Int) -> Date {
        var comps = DateComponents()
        comps.calendar = Calendar(identifier: .gregorian)
        comps.timeZone = TimeZone(secondsFromGMT: 0)
        comps.year = year; comps.month = month; comps.day = day
        comps.hour = hour; comps.minute = minute
        return comps.date ?? Date()
    }

    private static func makePeople() -> [Person] {
        [
            Person(id: 1, name: "Maya", coverFace: 9001, photos: 8, kind: "person"),
            Person(id: 2, name: "Liam", coverFace: 9002, photos: 6, kind: "person"),
            Person(id: 3, name: "Sofia", coverFace: 9003, photos: 4, kind: "person"),
            Person(id: 4, name: "Milo", coverFace: 9004, photos: 4, kind: "dog"),
        ]
    }

    private static func makePhotos() -> [DemoPhoto] {
        [
            // April 2026 — Big Sur Road Trip
            DemoPhoto(
                id: "demo-photo-01", title: "Bixby Bridge Golden Hour", filename: "IMG_4812.HEIC",
                monthKey: "2026-04", takenAt: date(2026, 4, 18, 19, 24),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: true,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 64, fNumber: 1.8, exposureTime: "1/1250", focalLen: 24,
                sizeBytes: 3_840_000, lat: 36.3714, lon: -121.9017, placeID: 101,
                placeName: "Big Sur", region: "California", country: "US",
                people: [1], tags: ["sunset", "ocean", "coast", "beach", "bridge", "golden hour", "road trip", "travel"],
                ocrText: nil, scene: .coastSunset(hueShift: 0.0)
            ),
            DemoPhoto(
                id: "demo-photo-02", title: "Milo Running on Pfeiffer Beach", filename: "IMG_4809.HEIC",
                monthKey: "2026-04", takenAt: date(2026, 4, 18, 17, 48),
                width: 3024, height: 4032, isVideo: false, durationS: nil, favorite: true,
                camera: "iPhone 16 Pro", lens: "77mm f/2.8", iso: 100, fNumber: 2.8, exposureTime: "1/2000", focalLen: 77,
                sizeBytes: 4_120_000, lat: 36.2383, lon: -121.8124, placeID: 101,
                placeName: "Big Sur", region: "California", country: "US",
                people: [4, 1], tags: ["dog", "pet", "golden retriever", "beach", "ocean", "sunset", "sand"],
                ocrText: nil, scene: .goldenRetriever
            ),
            DemoPhoto(
                id: "demo-photo-03", title: "Pacific Highway Cliffs", filename: "IMG_4795.MOV",
                monthKey: "2026-04", takenAt: date(2026, 4, 17, 16, 15),
                width: 3840, height: 2160, isVideo: true, durationS: 18.4, favorite: false,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 50, fNumber: 1.8, exposureTime: "1/240", focalLen: 24,
                sizeBytes: 42_600_000, lat: 36.2704, lon: -121.8081, placeID: 101,
                placeName: "Big Sur", region: "California", country: "US",
                people: [1, 2], tags: ["ocean", "coast", "cliffs", "waves", "road trip", "video"],
                ocrText: "HIGHWAY 1 SOUTH", scene: .coastSunset(hueShift: 0.08)
            ),
            DemoPhoto(
                id: "demo-photo-04", title: "Morning Pour-Over at Coast Cafe", filename: "IMG_4782.HEIC",
                monthKey: "2026-04", takenAt: date(2026, 4, 17, 8, 32),
                width: 3024, height: 4032, isVideo: false, durationS: nil, favorite: false,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 320, fNumber: 2.0, exposureTime: "1/250", focalLen: 35,
                sizeBytes: 6_210_000, lat: 36.2651, lon: -121.8012, placeID: 101,
                placeName: "Big Sur", region: "California", country: "US",
                people: [2], tags: ["coffee", "cafe", "espresso", "breakfast", "morning", "table"],
                ocrText: "BIG SUR ROASTERS\nSINGLE ORIGIN", scene: .cafeMorning
            ),

            // February 2026 — Reykjavik & Aurora
            DemoPhoto(
                id: "demo-photo-05", title: "Northern Lights Over Kirkjufell", filename: "DSCF2910.JPG",
                monthKey: "2026-02", takenAt: date(2026, 2, 14, 23, 12),
                width: 6000, height: 4000, isVideo: false, durationS: nil, favorite: true,
                camera: "Sony A7 IV", lens: "FE 20mm f/1.8 G", iso: 1600, fNumber: 1.8, exposureTime: "6", focalLen: 20,
                sizeBytes: 9_450_000, lat: 64.1466, lon: -21.9426, placeID: 102,
                placeName: "Reykjavik", region: "Capital Region", country: "IS",
                people: [1, 2], tags: ["aurora", "northern lights", "night", "stars", "sky", "winter", "snow", "mountain"],
                ocrText: nil, scene: .auroraNight
            ),
            DemoPhoto(
                id: "demo-photo-06", title: "Snowy Ridge at Dawn", filename: "DSCF2894.JPG",
                monthKey: "2026-02", takenAt: date(2026, 2, 13, 9, 44),
                width: 6000, height: 4000, isVideo: false, durationS: nil, favorite: false,
                camera: "Sony A7 IV", lens: "FE 35mm f/1.4 GM", iso: 100, fNumber: 5.6, exposureTime: "1/800", focalLen: 35,
                sizeBytes: 8_120_000, lat: 64.1282, lon: -21.8277, placeID: 102,
                placeName: "Reykjavik", region: "Capital Region", country: "IS",
                people: [], tags: ["snow", "winter", "mountain", "sunrise", "landscape", "cold"],
                ocrText: nil, scene: .alpineDawn(snow: true)
            ),
            DemoPhoto(
                id: "demo-photo-07", title: "Aurora Ribbon Over Fjord", filename: "DSCF2881.JPG",
                monthKey: "2026-02", takenAt: date(2026, 2, 12, 22, 35),
                width: 4000, height: 6000, isVideo: false, durationS: nil, favorite: true,
                camera: "Sony A7 IV", lens: "FE 20mm f/1.8 G", iso: 2000, fNumber: 1.8, exposureTime: "5", focalLen: 20,
                sizeBytes: 8_940_000, lat: 64.1501, lon: -21.9301, placeID: 102,
                placeName: "Reykjavik", region: "Capital Region", country: "IS",
                people: [1], tags: ["aurora", "northern lights", "night", "stars", "fjord", "reflection"],
                ocrText: nil, scene: .auroraNight
            ),
            DemoPhoto(
                id: "demo-photo-08", title: "Starlight Campfire", filename: "IMG_4410.HEIC",
                monthKey: "2026-02", takenAt: date(2026, 2, 11, 21, 18),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: false,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 1250, fNumber: 1.8, exposureTime: "1/4", focalLen: 24,
                sizeBytes: 3_620_000, lat: 64.1390, lon: -21.9150, placeID: 102,
                placeName: "Reykjavik", region: "Capital Region", country: "IS",
                people: [2, 3], tags: ["night", "stars", "camp", "winter", "portrait", "friends"],
                ocrText: nil, scene: .desertStars
            ),

            // November 2025 — Kyoto Autumn
            DemoPhoto(
                id: "demo-photo-09", title: "Crimson Maples at Kiyomizu", filename: "L1020411.JPG",
                monthKey: "2025-11", takenAt: date(2025, 11, 19, 16, 40),
                width: 4736, height: 3157, isVideo: false, durationS: nil, favorite: true,
                camera: "Leica Q3", lens: "Summilux 28mm f/1.7", iso: 200, fNumber: 2.8, exposureTime: "1/500", focalLen: 28,
                sizeBytes: 7_850_000, lat: 34.9949, lon: 135.7850, placeID: 103,
                placeName: "Kyoto", region: "Kansai", country: "JP",
                people: [1], tags: ["autumn", "fall", "temple", "trees", "red", "sunset", "architecture", "travel"],
                ocrText: nil, scene: .kyotoAutumn
            ),
            DemoPhoto(
                id: "demo-photo-10", title: "Arashiyama Bamboo Mist", filename: "L1020389.JPG",
                monthKey: "2025-11", takenAt: date(2025, 11, 18, 7, 15),
                width: 3157, height: 4736, isVideo: false, durationS: nil, favorite: true,
                camera: "Leica Q3", lens: "Summilux 28mm f/1.7", iso: 400, fNumber: 2.0, exposureTime: "1/320", focalLen: 28,
                sizeBytes: 7_110_000, lat: 35.0170, lon: 135.6713, placeID: 103,
                placeName: "Kyoto", region: "Kansai", country: "JP",
                people: [], tags: ["forest", "bamboo", "green", "mist", "morning", "nature", "trees"],
                ocrText: nil, scene: .forestMist
            ),
            DemoPhoto(
                id: "demo-photo-11", title: "Gion Lantern Alley", filename: "L1020354.JPG",
                monthKey: "2025-11", takenAt: date(2025, 11, 17, 18, 52),
                width: 4736, height: 3157, isVideo: false, durationS: nil, favorite: false,
                camera: "Leica Q3", lens: "Summilux 28mm f/1.7", iso: 800, fNumber: 1.7, exposureTime: "1/125", focalLen: 28,
                sizeBytes: 6_980_000, lat: 35.0037, lon: 135.7786, placeID: 103,
                placeName: "Kyoto", region: "Kansai", country: "JP",
                people: [1, 3], tags: ["street", "city", "lanterns", "evening", "architecture", "autumn"],
                ocrText: "GION TEA HOUSE", scene: .kyotoAutumn
            ),
            DemoPhoto(
                id: "demo-photo-12", title: "Matcha & Ceramic Cup", filename: "L1020312.JPG",
                monthKey: "2025-11", takenAt: date(2025, 11, 16, 14, 10),
                width: 3157, height: 4736, isVideo: false, durationS: nil, favorite: false,
                camera: "Leica Q3", lens: "Summilux 28mm f/1.7", iso: 250, fNumber: 2.0, exposureTime: "1/200", focalLen: 28,
                sizeBytes: 5_430_000, lat: 35.0116, lon: 135.7681, placeID: 103,
                placeName: "Kyoto", region: "Kansai", country: "JP",
                people: [3], tags: ["cafe", "coffee", "tea", "matcha", "ceramic", "minimal"],
                ocrText: nil, scene: .cafeMorning
            ),

            // August 2025 — Dolomites Hike
            DemoPhoto(
                id: "demo-photo-13", title: "Tre Cime Sunrise Ridge", filename: "IMG_3914.HEIC",
                monthKey: "2025-08", takenAt: date(2025, 8, 22, 6, 18),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: true,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 64, fNumber: 1.8, exposureTime: "1/1600", focalLen: 24,
                sizeBytes: 4_390_000, lat: 46.6187, lon: 12.3028, placeID: 104,
                placeName: "Cortina d'Ampezzo", region: "Dolomites", country: "IT",
                people: [1, 2], tags: ["mountain", "alps", "dolomites", "hike", "sunrise", "peaks", "summer"],
                ocrText: nil, scene: .alpineDawn(snow: false)
            ),
            DemoPhoto(
                id: "demo-photo-14", title: "Lago di Braies Reflection", filename: "IMG_3890.HEIC",
                monthKey: "2025-08", takenAt: date(2025, 8, 21, 19, 55),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: true,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 160, fNumber: 4.0, exposureTime: "1/400", focalLen: 35,
                sizeBytes: 7_290_000, lat: 46.6943, lon: 12.0854, placeID: 104,
                placeName: "Cortina d'Ampezzo", region: "Dolomites", country: "IT",
                people: [], tags: ["lake", "water", "reflection", "mountain", "alps", "twilight", "dolomites"],
                ocrText: nil, scene: .lakeTwilight
            ),
            DemoPhoto(
                id: "demo-photo-15", title: "Milo on the Alpine Trail", filename: "IMG_3871.MOV",
                monthKey: "2025-08", takenAt: date(2025, 8, 20, 13, 25),
                width: 3840, height: 2160, isVideo: true, durationS: 12.2, favorite: false,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 80, fNumber: 1.8, exposureTime: "1/500", focalLen: 24,
                sizeBytes: 28_400_000, lat: 46.5405, lon: 12.1357, placeID: 104,
                placeName: "Cortina d'Ampezzo", region: "Dolomites", country: "IT",
                people: [4, 2], tags: ["dog", "pet", "hike", "trail", "mountain", "summer", "video"],
                ocrText: nil, scene: .goldenRetriever
            ),
            DemoPhoto(
                id: "demo-photo-16", title: "Pine Forest Fog", filename: "IMG_3842.HEIC",
                monthKey: "2025-08", takenAt: date(2025, 8, 19, 8, 5),
                width: 3024, height: 4032, isVideo: false, durationS: nil, favorite: false,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 250, fNumber: 2.8, exposureTime: "1/320", focalLen: 35,
                sizeBytes: 5_900_000, lat: 46.5512, lon: 12.1489, placeID: 104,
                placeName: "Cortina d'Ampezzo", region: "Dolomites", country: "IT",
                people: [], tags: ["forest", "trees", "fog", "mist", "mountain", "nature"],
                ocrText: nil, scene: .forestMist
            ),

            // May 2025 — Lisbon Spring
            DemoPhoto(
                id: "demo-photo-17", title: "Alfama Pastel Rooftops", filename: "DSCF1940.JPG",
                monthKey: "2025-05", takenAt: date(2025, 5, 11, 18, 22),
                width: 4000, height: 3000, isVideo: false, durationS: nil, favorite: true,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 160, fNumber: 5.6, exposureTime: "1/640", focalLen: 35,
                sizeBytes: 6_640_000, lat: 38.7117, lon: -9.1303, placeID: 105,
                placeName: "Lisbon", region: "Lisboa", country: "PT",
                people: [1, 3], tags: ["city", "architecture", "pastel", "sunset", "rooftops", "tram", "spring"],
                ocrText: "ELECTRICO 28", scene: .pastelCity
            ),
            DemoPhoto(
                id: "demo-photo-18", title: "Botanical Glasshouse", filename: "DSCF1918.JPG",
                monthKey: "2025-05", takenAt: date(2025, 5, 10, 11, 40),
                width: 3000, height: 4000, isVideo: false, durationS: nil, favorite: false,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 200, fNumber: 2.8, exposureTime: "1/400", focalLen: 35,
                sizeBytes: 5_870_000, lat: 38.7165, lon: -9.1486, placeID: 105,
                placeName: "Lisbon", region: "Lisboa", country: "PT",
                people: [3], tags: ["plants", "greenhouse", "architecture", "botanical", "green", "glass"],
                ocrText: nil, scene: .greenhouse
            ),
            DemoPhoto(
                id: "demo-photo-19", title: "Tagus Estuary Sunset", filename: "DSCF1902.JPG",
                monthKey: "2025-05", takenAt: date(2025, 5, 9, 20, 14),
                width: 4000, height: 2667, isVideo: false, durationS: nil, favorite: false,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 320, fNumber: 2.8, exposureTime: "1/250", focalLen: 35,
                sizeBytes: 6_110_000, lat: 38.7071, lon: -9.1355, placeID: 105,
                placeName: "Lisbon", region: "Lisboa", country: "PT",
                people: [1], tags: ["sunset", "river", "ocean", "water", "golden hour", "city"],
                ocrText: nil, scene: .coastSunset(hueShift: -0.06)
            ),
            DemoPhoto(
                id: "demo-photo-20", title: "Warm Portrait in Chiado", filename: "DSCF1884.JPG",
                monthKey: "2025-05", takenAt: date(2025, 5, 8, 17, 5),
                width: 3000, height: 4000, isVideo: false, durationS: nil, favorite: false,
                camera: "Fujifilm X100VI", lens: "23mm f/2", iso: 200, fNumber: 2.0, exposureTime: "1/500", focalLen: 35,
                sizeBytes: 5_320_000, lat: 38.7107, lon: -9.1422, placeID: 105,
                placeName: "Lisbon", region: "Lisboa", country: "PT",
                people: [1, 2], tags: ["portrait", "friends", "street", "city", "golden hour"],
                ocrText: nil, scene: .portraitWarm(accent: 0.12)
            ),

            // December 2024 — Zurich Winter
            DemoPhoto(
                id: "demo-photo-21", title: "Lake Zurich Blue Hour", filename: "IMG_2704.HEIC",
                monthKey: "2024-12", takenAt: date(2024, 12, 22, 17, 12),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: true,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 400, fNumber: 1.8, exposureTime: "1/60", focalLen: 24,
                sizeBytes: 3_750_000, lat: 47.3667, lon: 8.5417, placeID: 106,
                placeName: "Zurich", region: "Zurich", country: "CH",
                people: [], tags: ["lake", "twilight", "winter", "city", "water", "blue hour", "lights"],
                ocrText: nil, scene: .lakeTwilight
            ),
            DemoPhoto(
                id: "demo-photo-22", title: "Milo in Fresh December Snow", filename: "IMG_2688.HEIC",
                monthKey: "2024-12", takenAt: date(2024, 12, 20, 10, 35),
                width: 3024, height: 4032, isVideo: false, durationS: nil, favorite: true,
                camera: "iPhone 16 Pro", lens: "48mm f/1.78", iso: 80, fNumber: 1.8, exposureTime: "1/1600", focalLen: 48,
                sizeBytes: 3_920_000, lat: 47.3769, lon: 8.5417, placeID: 106,
                placeName: "Zurich", region: "Zurich", country: "CH",
                people: [4], tags: ["dog", "pet", "snow", "winter", "park", "portrait"],
                ocrText: nil, scene: .goldenRetriever
            ),
            DemoPhoto(
                id: "demo-photo-23", title: "Alpine Pass Snowfall", filename: "IMG_2651.HEIC",
                monthKey: "2024-12", takenAt: date(2024, 12, 18, 14, 50),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: false,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 64, fNumber: 1.8, exposureTime: "1/2000", focalLen: 24,
                sizeBytes: 3_540_000, lat: 47.3510, lon: 8.5620, placeID: 106,
                placeName: "Zurich", region: "Zurich", country: "CH",
                people: [2], tags: ["snow", "alps", "mountain", "winter", "landscape"],
                ocrText: nil, scene: .alpineDawn(snow: true)
            ),
            DemoPhoto(
                id: "demo-photo-24", title: "Milo Sleeping by the Window", filename: "IMG_2612.HEIC",
                monthKey: "2024-12", takenAt: date(2024, 12, 14, 15, 20),
                width: 4032, height: 3024, isVideo: false, durationS: nil, favorite: false,
                camera: "iPhone 16 Pro", lens: "24mm f/1.78", iso: 200, fNumber: 1.8, exposureTime: "1/120", focalLen: 24,
                sizeBytes: 3_180_000, lat: 47.3712, lon: 8.5389, placeID: 106,
                placeName: "Zurich", region: "Zurich", country: "CH",
                people: [4, 1], tags: ["dog", "pet", "home", "cozy", "window", "winter"],
                ocrText: nil, scene: .portraitWarm(accent: -0.08)
            ),
        ]
    }

    private static func makeAlbums() -> [MutableAlbum] {
        [
            MutableAlbum(id: 1, title: "Big Sur Road Trip", assetIDs: ["demo-photo-01", "demo-photo-02", "demo-photo-03", "demo-photo-04"]),
            MutableAlbum(id: 2, title: "Northern Lights", assetIDs: ["demo-photo-05", "demo-photo-06", "demo-photo-07", "demo-photo-08"]),
            MutableAlbum(id: 3, title: "Kyoto Autumn", assetIDs: ["demo-photo-09", "demo-photo-10", "demo-photo-11", "demo-photo-12"]),
            MutableAlbum(id: 4, title: "Dolomites & Alps", assetIDs: ["demo-photo-13", "demo-photo-14", "demo-photo-15", "demo-photo-16", "demo-photo-21", "demo-photo-23"]),
            MutableAlbum(id: 5, title: "Milo the Golden", assetIDs: ["demo-photo-02", "demo-photo-15", "demo-photo-22", "demo-photo-24"]),
            MutableAlbum(id: 6, title: "Architecture & Coffee", assetIDs: ["demo-photo-04", "demo-photo-12", "demo-photo-17", "demo-photo-18"]),
        ]
    }

    private static func makeShares() -> [Share] {
        let now = Date()
        return [
            Share(
                id: "big-sur-2026",
                title: "Big Sur Road Trip",
                url: URL(string: "https://share.atlas-demo.local/s/big-sur-2026")!,
                createdAt: now.addingTimeInterval(-2 * 86400),
                expiresAt: now.addingTimeInterval(12 * 86400),
                state: .ready,
                doneBytes: 56_770_000,
                totalBytes: 56_770_000,
                count: 4,
                cover: "demo-photo-01",
                albumID: 1,
                allowDownload: true,
                hasPassword: true,
                showCover: true,
                error: nil,
                password: "coastline-26",
                live: true
            ),
        ]
    }

    private static func makeDriveFolders() -> [MutableDriveFolder] {
        [
            MutableDriveFolder(id: 10, parentID: nil, name: "Documents"),
            MutableDriveFolder(id: 20, parentID: nil, name: "Travel Plans"),
            MutableDriveFolder(id: 30, parentID: nil, name: "Design & Media"),
            MutableDriveFolder(id: 40, parentID: nil, name: "S3 Buckets"),
            MutableDriveFolder(id: 41, parentID: 40, name: "atlas-photos-backup"),
            MutableDriveFolder(id: 42, parentID: 40, name: "atlas-media-archive"),
            MutableDriveFolder(id: 43, parentID: 40, name: "homelab-snapshots"),
        ]
    }

    private static func makeDriveFiles() -> [MutableDriveFile] {
        [
            // Root files
            MutableDriveFile(
                id: 101, folderID: nil, name: "Welcome to Atlas Demo.md",
                hash: "demo-welcome-md", size: 1_420, mime: "text/markdown",
                modifiedAt: date(2026, 4, 19, 10, 0), trashed: false,
                content: """
                # Welcome to Atlas Demo Mode

                You are exploring Atlas completely offline using built-in sample data.
                No server connection is active and none of your real server credentials are modified.

                ## What You Can Try
                - **Library & Viewer**: Pinch to zoom the timeline, scrub by month, inspect EXIF & maps, favorite or organize photos.
                - **Albums & People**: Browse curated trips, face-clustered people & pets, and places on the map.
                - **Semantic Search**: Try queries like "Milo beach", "Kyoto autumn", "aurora 2026", or "coffee".
                - **Files & S3 Buckets**: Explore Drive folders, search file contents, preview documents, and inspect S3 bucket objects.
                - **Server & Settings**: View live simulated telemetry and exit Demo Mode at any time.
                """
            ),
            MutableDriveFile(
                id: 102, folderID: nil, name: "Quick Start Guide.txt",
                hash: "demo-quickstart-txt", size: 840, mime: "text/plain",
                modifiedAt: date(2026, 4, 15, 9, 30), trashed: false,
                content: """
                Atlas Quick Start
                =================
                1. Install Atlas on your Linux home server (Ubuntu + Tailscale).
                2. Run `atlas connect` to generate a one-tap pairing link.
                3. Exit Demo Mode in Settings and connect to your server.
                """
            ),

            // Documents
            MutableDriveFile(
                id: 201, folderID: 10, name: "Atlas Architecture Notes.md",
                hash: "demo-arch-md", size: 4_820, mime: "text/markdown",
                modifiedAt: date(2026, 4, 12, 14, 20), trashed: false,
                content: """
                # Atlas Storage & Indexing Architecture

                - **Originals**: Content-addressed immutable blobs on `/srv/bulk`.
                - **Thumbnails**: 512 px WebP & 384 px square JPEG grid tiles.
                - **Search**: Local GPU CLIP embeddings + face clustering + OCR.
                - **S3 Gateway**: Local S3-compatible buckets backed by ZFS/ext4 snapshots.
                """
            ),
            MutableDriveFile(
                id: 202, folderID: 10, name: "Q1 Budget 2026.csv",
                hash: "demo-budget-csv", size: 2_310, mime: "text/csv",
                modifiedAt: date(2026, 3, 31, 18, 0), trashed: false,
                content: """
                Category,Planned,Actual,Notes
                Hardware,450,420,16TB Exos spare drive
                Electricity,65,58,68W average server draw
                Domain & DNS,18,18,Annual renewal
                Cloud Backup,0,0,Self-hosted on Atlas
                """
            ),
            MutableDriveFile(
                id: 203, folderID: 10, name: "Homelab Network Diagram.txt",
                hash: "demo-network-txt", size: 1_960, mime: "text/plain",
                modifiedAt: date(2026, 2, 28, 11, 15), trashed: false,
                content: """
                Tailnet Topology (Zero Open Ports)
                ----------------------------------
                atlas-demo.ts.net:8787  -> atlas-server (Photos, Drive, System API)
                s3.atlas-demo.local     -> atlas-s3 (S3-compatible object gateway)
                iPhone / iPad / Mac     -> Direct WireGuard tunnel over Tailscale
                """
            ),

            // Travel Plans
            MutableDriveFile(
                id: 301, folderID: 20, name: "Kyoto Autumn Itinerary.md",
                hash: "demo-kyoto-md", size: 3_140, mime: "text/markdown",
                modifiedAt: date(2025, 11, 5, 19, 45), trashed: false,
                content: """
                # Kyoto Autumn Trip

                - Day 1: Arashiyama Bamboo Grove at 07:00
                - Day 2: Kiyomizu-dera maple foliage & Gion lantern walk
                - Day 3: Uji matcha tasting & Philosopher's Path
                """
            ),
            MutableDriveFile(
                id: 302, folderID: 20, name: "Big Sur Campgrounds.txt",
                hash: "demo-bigsur-txt", size: 1_520, mime: "text/plain",
                modifiedAt: date(2026, 4, 2, 16, 10), trashed: false,
                content: """
                Big Sur Coastal Stops
                - Bixby Creek Bridge turnout (golden hour)
                - Pfeiffer Beach (dog-friendly for Milo)
                - Kirk Creek Campground — Site 14
                """
            ),
            MutableDriveFile(
                id: 303, folderID: 20, name: "Iceland Aurora Forecast.json",
                hash: "demo-aurora-json", size: 1_180, mime: "application/json",
                modifiedAt: date(2026, 2, 10, 20, 0), trashed: false,
                content: """
                {
                  "location": "Reykjavik, Iceland",
                  "kp_index": 5.3,
                  "cloud_cover_pct": 12,
                  "best_window_utc": "22:00-01:30",
                  "spots": ["Kirkjufell", "Grotta Lighthouse", "Thingvellir"]
                }
                """
            ),

            // Design & Media
            MutableDriveFile(
                id: 401, folderID: 30, name: "Brand Palette.json",
                hash: "demo-palette-json", size: 680, mime: "application/json",
                modifiedAt: date(2026, 3, 14, 15, 0), trashed: false,
                content: """
                {
                  "oceanBlue": "#1A7AD6",
                  "glacierCyan": "#4CD1E0",
                  "typography": "SF Pro"
                }
                """
            ),
            MutableDriveFile(
                id: 402, folderID: 30, name: "Print Specs 4x6.txt",
                hash: "demo-print-txt", size: 920, mime: "text/plain",
                modifiedAt: date(2026, 1, 20, 12, 40), trashed: false,
                content: """
                Fine Art Print Settings
                - Paper: Hahnemuhle Photo Rag 308gsm
                - Color Space: Display P3 -> sRGB soft proof
                - Resolution: 300 DPI borderless
                """
            ),

            // S3 Bucket: atlas-photos-backup (folder 41)
            MutableDriveFile(
                id: 501, folderID: 41, name: "bucket-policy.json",
                hash: "demo-s3-policy-1", size: 940, mime: "application/json",
                modifiedAt: date(2026, 4, 18, 2, 0), trashed: false,
                content: """
                {
                  "bucket": "atlas-photos-backup",
                  "region": "us-local-1",
                  "endpoint": "https://s3.atlas-demo.local",
                  "versioning": "Enabled",
                  "objects": 14820,
                  "encryption": "AES256"
                }
                """
            ),
            MutableDriveFile(
                id: 502, folderID: 41, name: "2026-04-manifest.json",
                hash: "demo-s3-manifest-1", size: 128_400, mime: "application/json",
                modifiedAt: date(2026, 4, 19, 3, 15), trashed: false,
                content: """
                {
                  "bucket": "atlas-photos-backup",
                  "snapshot": "2026-04-19T03:15:00Z",
                  "verified_sha256": true,
                  "total_bytes": 184500000000
                }
                """
            ),
            MutableDriveFile(
                id: 503, folderID: 41, name: "thumbnails-v2.tar.zst",
                hash: "demo-s3-thumbs-zst", size: 412_800_000, mime: "application/zstd",
                modifiedAt: date(2026, 4, 17, 4, 0), trashed: false,
                content: "S3 Object Summary: s3://atlas-photos-backup/thumbnails-v2.tar.zst (412.8 MB, zstd archive)\n"
            ),

            // S3 Bucket: atlas-media-archive (folder 42)
            MutableDriveFile(
                id: 504, folderID: 42, name: "lifecycle-rules.json",
                hash: "demo-s3-lifecycle-2", size: 760, mime: "application/json",
                modifiedAt: date(2026, 3, 1, 1, 0), trashed: false,
                content: """
                {
                  "bucket": "atlas-media-archive",
                  "storage_class": "STANDARD_IA",
                  "retention_days": 3650,
                  "integrity_check": "weekly"
                }
                """
            ),
            MutableDriveFile(
                id: 505, folderID: 42, name: "raw-masters-2025.tar.zst",
                hash: "demo-s3-raw-2025", size: 8_420_000_000, mime: "application/zstd",
                modifiedAt: date(2026, 1, 2, 5, 30), trashed: false,
                content: "S3 Object Summary: s3://atlas-media-archive/raw-masters-2025.tar.zst (8.42 GB)\n"
            ),

            // S3 Bucket: homelab-snapshots (folder 43)
            MutableDriveFile(
                id: 506, folderID: 43, name: "pg-atlas-2026-04-19.sql.gz",
                hash: "demo-s3-pg-dump", size: 184_200_000, mime: "application/gzip",
                modifiedAt: date(2026, 4, 19, 4, 0), trashed: false,
                content: "S3 Object Summary: s3://homelab-snapshots/pg-atlas-2026-04-19.sql.gz (184.2 MB, encrypted PostgreSQL backup)\n"
            ),
            MutableDriveFile(
                id: 507, folderID: 43, name: "retention-report.txt",
                hash: "demo-s3-retention", size: 1_210, mime: "text/plain",
                modifiedAt: date(2026, 4, 19, 4, 5), trashed: false,
                content: """
                Homelab Snapshots Retention Report
                ----------------------------------
                Daily snapshots kept: 30
                Monthly snapshots kept: 12
                Last verification: OK (0 checksum mismatches)
                """
            ),

            // Deleted Files (Trash)
            MutableDriveFile(
                id: 601, folderID: nil, name: "Old Draft Notes.txt",
                hash: "demo-trash-1", size: 512, mime: "text/plain",
                modifiedAt: date(2026, 2, 1, 9, 0), trashed: true,
                content: "Superseded draft notes stored in Deleted Files."
            ),
        ]
    }
}

// MARK: - Procedural Photographic & Avatar Renderer

/// Generates crisp, high-resolution procedural sample photography and person/pet
/// avatars on demand so Demo Mode works 100% offline with zero network calls.
final class DemoRenderer: @unchecked Sendable {
    static let shared = DemoRenderer()

    private let cache = NSCache<NSString, PlatformImage>()

    private init() {
        cache.countLimit = 256
        cache.totalCostLimit = 128 << 20
    }

    func clearCache() {
        cache.removeAllObjects()
    }

    func cachedGrid(id: String, pixels: Int) -> PlatformImage? {
        cache.object(forKey: "grid:\(id)@\(pixels)" as NSString)
    }

    func gridImage(id: String, pixels: Int) -> PlatformImage? {
        let key = "grid:\(id)@\(pixels)" as NSString
        if let hit = cache.object(forKey: key) { return hit }
        let side = max(96, min(pixels, 512))
        guard let cg = renderPhoto(id: id, width: side, height: side) else { return nil }
        let img = Self.wrap(cg)
        cache.setObject(img, forKey: key, cost: img.decodedCost)
        return img
    }

    func cached(url: URL, maxPixel: CGFloat?) -> PlatformImage? {
        cache.object(forKey: urlKey(url, maxPixel))
    }

    func image(for url: URL, maxPixel: CGFloat?) -> PlatformImage? {
        let key = urlKey(url, maxPixel)
        if let hit = cache.object(forKey: key) { return hit }

        let parts = url.pathComponents
        let cg: CGImage?
        if let i = parts.lastIndex(of: "faces"), parts.count > i + 2, parts[i + 2] == "crop",
           let faceID = Int64(parts[i + 1]) {
            let side = Int(min(max(maxPixel ?? 256, 128), 512))
            cg = renderAvatar(faceID: faceID, side: side)
        } else if let i = parts.lastIndex(of: "assets"), parts.count > i + 1 {
            let id = parts[i + 1]
            let requested = Int(maxPixel ?? (parts.contains("2048") || parts.contains("original") ? 1400 : 512))
            let maxSide = max(160, min(requested, 1600))
            let photo = DemoStore.shared.photo(id: id)
            let w = photo?.width ?? 4032
            let h = photo?.height ?? 3024
            let scale = Double(maxSide) / Double(max(w, h))
            let rw = max(120, Int((Double(w) * scale).rounded()))
            let rh = max(120, Int((Double(h) * scale).rounded()))
            cg = renderPhoto(id: id, width: rw, height: rh)
        } else {
            cg = nil
        }

        guard let cg else { return nil }
        let img = Self.wrap(cg)
        cache.setObject(img, forKey: key, cost: img.decodedCost)
        return img
    }

    func writeShareableJPEG(id: String, named name: String, in folder: URL) -> URL? {
        guard let cg = renderPhoto(id: id, width: 1200, height: 900) else { return nil }
        let dest = folder.appendingPathComponent("\(name).jpg")
        try? FileManager.default.removeItem(at: dest)
        guard let destination = CGImageDestinationCreateWithURL(dest as CFURL, UTType.jpeg.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(destination, cg, [kCGImageDestinationLossyCompressionQuality: 0.9] as CFDictionary)
        return CGImageDestinationFinalize(destination) ? dest : nil
    }

    private func urlKey(_ url: URL, _ maxPixel: CGFloat?) -> NSString {
        "url:\(url.absoluteString)#\(Int(maxPixel ?? 0))" as NSString
    }

    private static func wrap(_ cg: CGImage) -> PlatformImage {
        #if os(iOS)
        UIImage(cgImage: cg)
        #else
        NSImage(cgImage: cg)
        #endif
    }

    // MARK: - CoreGraphics Scene Painting

    private func renderPhoto(id: String, width: Int, height: Int) -> CGImage? {
        let style = DemoStore.shared.photo(id: id)?.scene ?? .coastSunset(hueShift: 0)
        let rawSeed = id.unicodeScalars.reduce(UInt64(0)) { ($0 &* 31) &+ UInt64($1.value) }
        let seed = Int(rawSeed % 1_000_000)
        let space = CGColorSpace(name: CGColorSpace.sRGB)!
        let info = CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue
        guard let ctx = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                                  bytesPerRow: 0, space: space, bitmapInfo: info) else { return nil }
        let w = CGFloat(width), h = CGFloat(height)
        let rect = CGRect(x: 0, y: 0, width: w, height: h)

        switch style {
        case .coastSunset(let shift):
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.14 + shift, 0.24, 0.48),
                rgba(0.76, 0.42 + shift, 0.36),
                rgba(0.96, 0.72, 0.44),
                rgba(0.16, 0.26, 0.40),
            ], locations: [0, 0.42, 0.62, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.66, y: h * 0.46), radius: w * 0.28, color: rgba(1.0, 0.90, 0.68, 0.85))
            // Ocean horizon shimmer
            ctx.setFillColor(rgba(0.10, 0.18, 0.30, 0.88))
            ctx.fill(CGRect(x: 0, y: 0, width: w, height: h * 0.38))
            drawGlow(ctx, center: CGPoint(x: w * 0.66, y: h * 0.34), radius: w * 0.24, color: rgba(0.98, 0.76, 0.46, 0.45))
            // Headland cliff silhouette
            drawRidge(ctx, width: w, height: h, baseY: h * 0.34, peakY: h * 0.54, color: rgba(0.09, 0.11, 0.16, 0.94))

        case .alpineDawn(let snow):
            drawLinearGradient(ctx, rect, colors: snow
                ? [rgba(0.18, 0.30, 0.50), rgba(0.68, 0.78, 0.90), rgba(0.95, 0.90, 0.86)]
                : [rgba(0.16, 0.28, 0.52), rgba(0.56, 0.52, 0.68), rgba(0.94, 0.68, 0.54)],
                locations: [0, 0.55, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.28, y: h * 0.64), radius: w * 0.32, color: rgba(1.0, 0.88, 0.76, 0.55))
            drawMountainRange(ctx, width: w, height: h, yBase: h * 0.36, amp: h * 0.28, seed: seed + 1,
                              color: snow ? rgba(0.78, 0.84, 0.92, 0.95) : rgba(0.32, 0.34, 0.46, 0.88))
            drawMountainRange(ctx, width: w, height: h, yBase: h * 0.22, amp: h * 0.22, seed: seed + 7,
                              color: snow ? rgba(0.24, 0.32, 0.44, 0.92) : rgba(0.15, 0.18, 0.26, 0.95))

        case .auroraNight:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.03, 0.06, 0.14),
                rgba(0.05, 0.14, 0.24),
                rgba(0.04, 0.08, 0.16),
            ], locations: [0, 0.55, 1.0])
            drawStars(ctx, width: w, height: h, count: 42, seed: seed)
            // Flowing green & cyan aurora curtains
            drawGlow(ctx, center: CGPoint(x: w * 0.35, y: h * 0.68), radius: w * 0.42, color: rgba(0.16, 0.92, 0.58, 0.52))
            drawGlow(ctx, center: CGPoint(x: w * 0.68, y: h * 0.62), radius: w * 0.36, color: rgba(0.20, 0.82, 0.88, 0.44))
            drawGlow(ctx, center: CGPoint(x: w * 0.52, y: h * 0.78), radius: w * 0.28, color: rgba(0.55, 0.35, 0.92, 0.28))
            drawMountainRange(ctx, width: w, height: h, yBase: h * 0.18, amp: h * 0.24, seed: seed + 3, color: rgba(0.04, 0.06, 0.10, 0.98))

        case .kyotoAutumn:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.24, 0.14, 0.18),
                rgba(0.72, 0.24, 0.18),
                rgba(0.92, 0.54, 0.22),
            ], locations: [0, 0.52, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.5, y: h * 0.58), radius: w * 0.38, color: rgba(1.0, 0.76, 0.36, 0.62))
            drawBokeh(ctx, width: w, height: h, count: 14, seed: seed, palette: [
                rgba(0.86, 0.20, 0.16, 0.55),
                rgba(0.96, 0.48, 0.18, 0.48),
                rgba(0.98, 0.78, 0.32, 0.42),
            ])
            // Subtle torii / pagoda silhouette
            ctx.setFillColor(rgba(0.14, 0.06, 0.08, 0.88))
            ctx.fill(CGRect(x: 0, y: 0, width: w, height: h * 0.20))
            ctx.fill(CGRect(x: w * 0.34, y: h * 0.18, width: w * 0.045, height: h * 0.34))
            ctx.fill(CGRect(x: w * 0.615, y: h * 0.18, width: w * 0.045, height: h * 0.34))
            ctx.fill(CGRect(x: w * 0.26, y: h * 0.48, width: w * 0.48, height: h * 0.045))
            ctx.fill(CGRect(x: w * 0.30, y: h * 0.40, width: w * 0.40, height: h * 0.028))

        case .pastelCity:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.32, 0.56, 0.82),
                rgba(0.86, 0.72, 0.66),
                rgba(0.96, 0.84, 0.68),
            ], locations: [0, 0.58, 1.0])
            let buildings: [(CGFloat, CGFloat, CGFloat, CGColor)] = [
                (0.00, 0.28, 0.48, rgba(0.90, 0.62, 0.50, 0.96)),
                (0.24, 0.26, 0.58, rgba(0.94, 0.80, 0.52, 0.96)),
                (0.47, 0.28, 0.52, rgba(0.82, 0.50, 0.46, 0.96)),
                (0.72, 0.30, 0.44, rgba(0.52, 0.68, 0.74, 0.96)),
            ]
            for (x, bw, bh, col) in buildings {
                ctx.setFillColor(col)
                ctx.fill(CGRect(x: x * w, y: 0, width: bw * w, height: bh * h))
            }

        case .lakeTwilight:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.08, 0.16, 0.34),
                rgba(0.20, 0.38, 0.58),
                rgba(0.12, 0.24, 0.40),
            ], locations: [0, 0.48, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.52, y: h * 0.54), radius: w * 0.34, color: rgba(0.45, 0.76, 0.92, 0.45))
            drawMountainRange(ctx, width: w, height: h, yBase: h * 0.44, amp: h * 0.18, seed: seed, color: rgba(0.10, 0.16, 0.26, 0.92))
            // Mirror water reflection
            ctx.setFillColor(rgba(0.07, 0.15, 0.26, 0.78))
            ctx.fill(CGRect(x: 0, y: 0, width: w, height: h * 0.44))
            drawGlow(ctx, center: CGPoint(x: w * 0.52, y: h * 0.26), radius: w * 0.26, color: rgba(0.42, 0.72, 0.88, 0.28))

        case .forestMist:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.76, 0.84, 0.80),
                rgba(0.32, 0.48, 0.40),
                rgba(0.10, 0.22, 0.17),
            ], locations: [0, 0.5, 1.0])
            for i in 0..<9 {
                let x = w * (CGFloat(i) / 8.5 + 0.04)
                let tw = w * (0.025 + CGFloat((i * 7 + seed) % 4) * 0.008)
                ctx.setFillColor(rgba(0.07, 0.16, 0.12, i % 2 == 0 ? 0.82 : 0.45))
                ctx.fill(CGRect(x: x, y: 0, width: tw, height: h))
            }
            drawGlow(ctx, center: CGPoint(x: w * 0.5, y: h * 0.62), radius: w * 0.48, color: rgba(0.86, 0.94, 0.88, 0.34))

        case .desertStars:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.05, 0.07, 0.16),
                rgba(0.14, 0.14, 0.26),
                rgba(0.28, 0.18, 0.16),
            ], locations: [0, 0.62, 1.0])
            drawStars(ctx, width: w, height: h, count: 55, seed: seed + 11)
            drawGlow(ctx, center: CGPoint(x: w * 0.5, y: h * 0.24), radius: w * 0.22, color: rgba(1.0, 0.58, 0.24, 0.72))
            drawRidge(ctx, width: w, height: h, baseY: h * 0.18, peakY: h * 0.30, color: rgba(0.08, 0.06, 0.08, 0.96))

        case .cafeMorning:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.88, 0.80, 0.70),
                rgba(0.68, 0.52, 0.38),
                rgba(0.36, 0.24, 0.18),
            ], locations: [0, 0.55, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.25, y: h * 0.78), radius: w * 0.45, color: rgba(1.0, 0.95, 0.84, 0.48))
            // Ceramic cup top-down circle
            let cupR = min(w, h) * 0.22
            let center = CGPoint(x: w * 0.52, y: h * 0.46)
            ctx.setFillColor(rgba(0.95, 0.93, 0.89, 0.96))
            ctx.fillEllipse(in: CGRect(x: center.x - cupR, y: center.y - cupR, width: cupR * 2, height: cupR * 2))
            let innerR = cupR * 0.78
            ctx.setFillColor(rgba(0.42, 0.26, 0.15, 0.98))
            ctx.fillEllipse(in: CGRect(x: center.x - innerR, y: center.y - innerR, width: innerR * 2, height: innerR * 2))
            let foamR = innerR * 0.48
            ctx.setFillColor(rgba(0.90, 0.82, 0.70, 0.82))
            ctx.fillEllipse(in: CGRect(x: center.x - foamR, y: center.y - foamR * 0.75, width: foamR * 2, height: foamR * 1.5))

        case .goldenRetriever:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.42, 0.68, 0.88),
                rgba(0.88, 0.82, 0.68),
                rgba(0.76, 0.62, 0.44),
            ], locations: [0, 0.52, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.72, y: h * 0.78), radius: w * 0.35, color: rgba(1.0, 0.92, 0.74, 0.62))
            // Warm golden silhouette of Milo
            let cx = w * 0.5, cy = h * 0.44
            let r = min(w, h) * 0.20
            ctx.setFillColor(rgba(0.82, 0.58, 0.28, 0.96))
            ctx.fillEllipse(in: CGRect(x: cx - r * 1.15, y: cy - r * 1.4, width: r * 2.3, height: r * 1.8))
            ctx.setFillColor(rgba(0.88, 0.66, 0.34, 0.98))
            ctx.fillEllipse(in: CGRect(x: cx - r * 0.78, y: cy - r * 0.2, width: r * 1.56, height: r * 1.48))
            // Floppy ears
            ctx.setFillColor(rgba(0.72, 0.48, 0.20, 0.96))
            ctx.fillEllipse(in: CGRect(x: cx - r * 1.05, y: cy + r * 0.1, width: r * 0.46, height: r * 0.95))
            ctx.fillEllipse(in: CGRect(x: cx + r * 0.59, y: cy + r * 0.1, width: r * 0.46, height: r * 0.95))

        case .greenhouse:
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.84, 0.92, 0.88),
                rgba(0.42, 0.64, 0.52),
                rgba(0.14, 0.32, 0.24),
            ], locations: [0, 0.52, 1.0])
            // Glass arch grid lines
            ctx.setStrokeColor(rgba(1.0, 1.0, 1.0, 0.35))
            ctx.setLineWidth(max(1.5, w * 0.006))
            for step in 1..<5 {
                let x = w * CGFloat(step) / 5.0
                ctx.move(to: CGPoint(x: x, y: 0))
                ctx.addLine(to: CGPoint(x: x, y: h))
            }
            ctx.strokePath()
            drawBokeh(ctx, width: w, height: h, count: 12, seed: seed, palette: [
                rgba(0.22, 0.56, 0.36, 0.55),
                rgba(0.48, 0.78, 0.52, 0.42),
            ])

        case .portraitWarm(let accent):
            drawLinearGradient(ctx, rect, colors: [
                rgba(0.86 + accent, 0.62, 0.46),
                rgba(0.48, 0.34, 0.44),
                rgba(0.18, 0.16, 0.24),
            ], locations: [0, 0.55, 1.0])
            drawGlow(ctx, center: CGPoint(x: w * 0.34, y: h * 0.70), radius: w * 0.42, color: rgba(1.0, 0.82, 0.62, 0.55))
            drawBokeh(ctx, width: w, height: h, count: 10, seed: seed, palette: [
                rgba(1.0, 0.86, 0.64, 0.32),
                rgba(0.92, 0.56, 0.48, 0.28),
            ])
        }

        return ctx.makeImage()
    }

    private func renderAvatar(faceID: Int64, side: Int) -> CGImage? {
        let space = CGColorSpace(name: CGColorSpace.sRGB)!
        let info = CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue
        guard let ctx = CGContext(data: nil, width: side, height: side, bitsPerComponent: 8,
                                  bytesPerRow: 0, space: space, bitmapInfo: info) else { return nil }
        let s = CGFloat(side)
        let rect = CGRect(x: 0, y: 0, width: s, height: s)

        let palettes: [Int64: (CGColor, CGColor, Bool)] = [
            9001: (rgba(0.18, 0.48, 0.78), rgba(0.42, 0.76, 0.86), false),
            9002: (rgba(0.26, 0.34, 0.56), rgba(0.48, 0.58, 0.78), false),
            9003: (rgba(0.68, 0.36, 0.46), rgba(0.90, 0.64, 0.56), false),
            9004: (rgba(0.76, 0.54, 0.24), rgba(0.94, 0.78, 0.48), true),
        ]
        let (c1, c2, isDog) = palettes[faceID] ?? (rgba(0.28, 0.44, 0.66), rgba(0.52, 0.72, 0.86), false)
        drawLinearGradient(ctx, rect, colors: [c1, c2], locations: [0, 1])

        if isDog {
            ctx.setFillColor(rgba(1, 1, 1, 0.88))
            ctx.fillEllipse(in: CGRect(x: s * 0.27, y: s * 0.26, width: s * 0.46, height: s * 0.46))
            ctx.fillEllipse(in: CGRect(x: s * 0.16, y: s * 0.34, width: s * 0.18, height: s * 0.34))
            ctx.fillEllipse(in: CGRect(x: s * 0.66, y: s * 0.34, width: s * 0.18, height: s * 0.34))
        } else {
            ctx.setFillColor(rgba(1, 1, 1, 0.88))
            ctx.fillEllipse(in: CGRect(x: s * 0.33, y: s * 0.50, width: s * 0.34, height: s * 0.34))
            ctx.fillEllipse(in: CGRect(x: s * 0.18, y: s * 0.04, width: s * 0.64, height: s * 0.44))
        }
        return ctx.makeImage()
    }

    // MARK: - Drawing Primitives

    private func rgba(_ r: Double, _ g: Double, _ b: Double, _ a: Double = 1.0) -> CGColor {
        CGColor(srgbRed: CGFloat(max(0, min(1, r))),
                green: CGFloat(max(0, min(1, g))),
                blue: CGFloat(max(0, min(1, b))),
                alpha: CGFloat(max(0, min(1, a))))
    }

    private func drawLinearGradient(_ ctx: CGContext, _ rect: CGRect, colors: [CGColor], locations: [CGFloat]) {
        guard let grad = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB)!,
                                    colors: colors as CFArray, locations: locations) else { return }
        ctx.drawLinearGradient(grad,
                               start: CGPoint(x: rect.midX, y: rect.maxY),
                               end: CGPoint(x: rect.midX, y: rect.minY),
                               options: [])
    }

    private func drawGlow(_ ctx: CGContext, center: CGPoint, radius: CGFloat, color: CGColor) {
        let clear = color.copy(alpha: 0) ?? rgba(1, 1, 1, 0)
        guard let grad = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB)!,
                                    colors: [color, clear] as CFArray, locations: [0, 1]) else { return }
        ctx.drawRadialGradient(grad, startCenter: center, startRadius: 0, endCenter: center, endRadius: radius, options: [])
    }

    private func drawMountainRange(_ ctx: CGContext, width w: CGFloat, height h: CGFloat,
                                   yBase: CGFloat, amp: CGFloat, seed: Int, color: CGColor) {
        ctx.setFillColor(color)
        ctx.beginPath()
        ctx.move(to: CGPoint(x: 0, y: 0))
        ctx.addLine(to: CGPoint(x: 0, y: yBase))
        let steps = 8
        for i in 1...steps {
            let x = w * CGFloat(i) / CGFloat(steps)
            let wave = abs(sin(Double(i * 13 + seed) * 0.75))
            let y = yBase + amp * CGFloat(wave)
            ctx.addLine(to: CGPoint(x: x, y: y))
        }
        ctx.addLine(to: CGPoint(x: w, y: 0))
        ctx.closePath()
        ctx.fillPath()
    }

    private func drawRidge(_ ctx: CGContext, width w: CGFloat, height h: CGFloat,
                           baseY: CGFloat, peakY: CGFloat, color: CGColor) {
        ctx.setFillColor(color)
        ctx.beginPath()
        ctx.move(to: CGPoint(x: 0, y: 0))
        ctx.addLine(to: CGPoint(x: 0, y: peakY))
        ctx.addCurve(
            to: CGPoint(x: w * 0.62, y: baseY),
            control1: CGPoint(x: w * 0.24, y: peakY * 1.04),
            control2: CGPoint(x: w * 0.42, y: baseY * 1.12)
        )
        ctx.addLine(to: CGPoint(x: w, y: baseY * 0.85))
        ctx.addLine(to: CGPoint(x: w, y: 0))
        ctx.closePath()
        ctx.fillPath()
    }

    private func drawStars(_ ctx: CGContext, width w: CGFloat, height h: CGFloat, count: Int, seed: Int) {
        let s = abs(seed % 1_000_000)
        for i in 0..<count {
            let rx = CGFloat(((i &* 97 &+ s &* 13) % 997)) / 997.0
            let ry = 0.42 + 0.56 * CGFloat(((i &* 53 &+ s &* 29) % 991)) / 991.0
            let r = max(1.0, w * (i % 5 == 0 ? 0.004 : 0.0022))
            ctx.setFillColor(rgba(1, 1, 1, i % 3 == 0 ? 0.85 : 0.45))
            ctx.fillEllipse(in: CGRect(x: rx * w, y: ry * h, width: r, height: r))
        }
    }

    private func drawBokeh(_ ctx: CGContext, width w: CGFloat, height h: CGFloat,
                           count: Int, seed: Int, palette: [CGColor]) {
        let s = abs(seed % 1_000_000)
        for i in 0..<count {
            let rx = CGFloat(((i &* 83 &+ s &* 17) % 887)) / 887.0
            let ry = CGFloat(((i &* 61 &+ s &* 31) % 881)) / 881.0
            let r = min(w, h) * (0.04 + CGFloat(i % 4) * 0.025)
            ctx.setFillColor(palette[i % palette.count])
            ctx.fillEllipse(in: CGRect(x: rx * w - r, y: ry * h - r, width: r * 2, height: r * 2))
        }
    }
}
