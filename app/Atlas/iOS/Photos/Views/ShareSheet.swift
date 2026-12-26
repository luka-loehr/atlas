import SwiftUI
import UIKit

/// A bundle of downloaded original files for `.sheet(item:)` presentation.
/// Download originals first via `PhotoClient`, then set `shareBundle`.
struct ShareBundle: Identifiable {
    let id = UUID()
    let urls: [URL]
}

/// SwiftUI wrapper around `UIActivityViewController` for sharing local file URLs
/// (more reliable than `ShareLink` for multi-file batches and videos).
struct ShareSheet: UIViewControllerRepresentable {
    /// File URLs, or a link and its password as text.
    let items: [Any]

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: items, applicationActivities: nil)
    }

    func updateUIViewController(_ vc: UIActivityViewController, context: Context) {}
}
