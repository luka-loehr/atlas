// Run with app/Tests/run-cache.sh on a Mac with Xcode.
import Foundation
import ImageIO

private func checkNames() {
    var ids = ["", "c0ffeE_10-42", "München", "📷", "a/b.c", "e\u{301}", "一"]
    ids += (0..<128).map { "a" + String(UnicodeScalar($0)!) }
    for id in ids {
        let expected = String(id.unicodeScalars.map {
            CharacterSet.alphanumerics.contains($0) || $0 == "-" || $0 == "_" ? Character($0) : "_"
        })
        precondition(MediaStore.safe(id) == expected)
    }
}

private func sampleJPEG() -> Data {
    let bitmap = CGContext(data: nil, width: 16, height: 16, bitsPerComponent: 8, bytesPerRow: 0,
                           space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
    bitmap.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)
    bitmap.fill(CGRect(x: 0, y: 0, width: 16, height: 16))
    let data = NSMutableData()
    let destination = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(destination, bitmap.makeImage()!, nil)
    precondition(CGImageDestinationFinalize(destination))
    return data as Data
}

private func checkTiles() async throws {
    let fm = FileManager.default
    let support = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? fm.removeItem(at: support) }
    precondition(GridTiles.diskBytes(in: support) == 0)
    precondition(!fm.fileExists(atPath: support.path))
    let grid = GridTiles(support: support)
    let index = support.appendingPathComponent("GridTiles/index.json")
    let jpeg = sampleJPEG()
    let slotBytes = Int64(GridTiles.miniSide * GridTiles.miniSide * 4)

    precondition(!grid.store("invalid", jpeg: Data()))
    precondition(grid.store("aa-first", jpeg: jpeg))
    await grid.flush(force: false)
    precondition(grid.mini("aa-first")?.width == GridTiles.miniSide)
    precondition(!fm.fileExists(atPath: index.path))
    precondition(GridTiles.diskBytes(in: support) == slotBytes + Int64(jpeg.count))

    // Fail an atomic save and retry it with no further changes.
    try fm.createDirectory(at: index, withIntermediateDirectories: false)
    try jpeg.write(to: index.appendingPathComponent("occupied"))
    let failed = await grid.flush()
    precondition(!failed)
    try fm.removeItem(at: index)
    let ok = await grid.flush()
    precondition(ok)
    let saved = try Data(contentsOf: index)
    let snapshot = try JSONDecoder().decode([String: Int].self, from: saved)
    precondition(snapshot == ["aa-first": 0])
    // Neither a pending JPEG write nor a separate pinned WebP counts as a grid tile.
    let pending = support.appendingPathComponent("GridTiles/sharp/aa/pending.jpg.tmp")
    let other = support.appendingPathComponent("Thumbs512/aa/aa-first.webp")
    try fm.createDirectory(at: other.deletingLastPathComponent(), withIntermediateDirectories: true)
    try jpeg.write(to: pending)
    try jpeg.write(to: other)
    precondition(GridTiles.diskBytes(in: support) == slotBytes + Int64(jpeg.count + saved.count))
    precondition(fm.fileExists(atPath: pending.path) && fm.fileExists(atPath: other.path))

    grid.forget("aa-first")
    // The mini file keeps the old slot until it is reused.
    precondition(GridTiles.diskBytes(in: support) == slotBytes + Int64(saved.count))
    precondition(grid.store("bb-next", jpeg: jpeg))
    // The existing on-disk index must never refer to a different image.
    await grid.flush()
    let reopened = GridTiles(support: support)
    let fresh = try JSONDecoder().decode([String: Int].self, from: Data(contentsOf: index))
    precondition(fresh == ["bb-next": 1])
    precondition(reopened.mini("aa-first") == nil && reopened.mini("bb-next") != nil)
    precondition(reopened.store("cc-after", jpeg: jpeg))
    await reopened.flush()
    let after = try JSONDecoder().decode([String: Int].self, from: Data(contentsOf: index))
    precondition(after == ["bb-next": 1, "cc-after": 0])

    for batch in 0..<10 {
        for offset in 0..<48 {
            precondition(reopened.store("dd-\(batch)-\(offset)", jpeg: jpeg))
        }
        let flushed = await reopened.flush(force: false)
        precondition(flushed)
        let current = try JSONDecoder().decode([String: Int].self, from: Data(contentsOf: index))
        precondition(current.count == (batch == 9 ? 482 : 2))
    }
    let indexBytes = try Data(contentsOf: index).count
    let allTiles = 482 * (slotBytes + Int64(jpeg.count))
    precondition(GridTiles.diskBytes(in: support) == allTiles + Int64(indexBytes))
}

checkNames()
try await checkTiles()
print("Cache tests passed")
