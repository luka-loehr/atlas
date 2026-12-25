import Foundation
import Observation

/// Selection state for the photo grid. Tracked by asset ID (SHA-256 hash,
/// `Asset.id`). `@Observable` so the grid and toolbars react automatically.
@MainActor
@Observable
final class Selection {
    /// Whether selection mode is active (tap toggles selection instead of opening).
    var active = false
    /// Currently selected asset IDs.
    var ids: Set<String> = []

    var count: Int { ids.count }
    var isEmpty: Bool { ids.isEmpty }

    func toggle(_ id: String) {
        if ids.contains(id) { ids.remove(id) } else { ids.insert(id) }
    }

    func selectAll(_ all: [String]) {
        ids = Set(all)
    }

    func clear() {
        ids.removeAll()
    }

    func enter(with id: String? = nil) {
        active = true
        if let id { ids.insert(id) }
    }

    func exit() {
        active = false
        ids.removeAll()
    }
}
