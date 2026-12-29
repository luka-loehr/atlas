import SwiftUI
import AppKit

/// The photo grid of the Mac app.
///
/// One view draws the whole grid with a recycled pool of Core Animation
/// layers, so scrolling a library of tens of thousands of photos costs what
/// moving a few dozen layers costs: no view per cell, no layer trees built,
/// no tracking areas, nothing decoded or color-matched on the main thread
/// (thumbnails come from the pinned store, decoded and converted to the
/// display's format on the decode queue). Only the rows on screen exist;
/// the rows a screen ahead are decoded in the background.
///
/// A click opens a photo, as on the iPhone; ⌘-click selects and ⇧-click
/// extends, as in the Finder, dragging from below the photos draws a
/// selection rectangle, the arrow keys move the selection (⇧ extends it),
/// Return or Space opens, a right click opens the context
/// menu for what is selected, pinching zooms, ⌘A selects all. Photos drag
/// out as their originals (into the Finder, Mail, any app that takes files)
/// and onto an album in the sidebar.
struct MacPhotoGrid: NSViewRepresentable {
    let assets: [Asset]
    /// Changes whenever `assets` does; compared instead of the array.
    let revision: Int
    let cellSize: CGFloat
    @Binding var selection: Set<String>
    /// The library opens at its end, on the newest photos (like Photos).
    var startAtEnd = false
    var personID: Int64?
    /// A request to bring a photo into view (the one the viewer closed on).
    var reveal: String?
    var onOpen: (Asset) -> Void
    var menu: (Set<String>) -> NSMenu? = { _ in nil }
    var onTopIndex: (Int) -> Void = { _ in }
    /// The first and last photo on screen.
    var onVisible: (Int, Int) -> Void = { _, _ in }
    var onFavoriteKey: () -> Void = {}
    var onZoom: (Int) -> Void = { _ in }

    // A scrollable document can be hundreds of thousands of points tall.
    // Only the viewport participates in split-view sizing.
    func sizeThatFits(_ proposal: ProposedViewSize, nsView: NSScrollView, context: Context) -> CGSize? {
        let size = proposal.replacingUnspecifiedDimensions(by: CGSize(width: 640, height: 480))
        return CGSize(width: size.width.isFinite ? size.width : 100_000,
                      height: size.height.isFinite ? size.height : 100_000)
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = ToolbarInsetScrollView()
        scroll.automaticallyAdjustsContentInsets = false
        scroll.hasVerticalScroller = true
        scroll.scrollerStyle = .overlay
        scroll.verticalScroller?.isHidden = true
        scroll.autohidesScrollers = true
        scroll.drawsBackground = false
        let grid = PhotoGridView()
        grid.host = self
        scroll.documentView = grid
        grid.attach(to: scroll)
        grid.cellSize = cellSize
        grid.load(assets, revision: revision, selection: selection, startAtEnd: startAtEnd)
        SlimScrollIndicator.attach(to: scroll)
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        guard let grid = scroll.documentView as? PhotoGridView else { return }
        let switched = grid.host?.personID != personID
        grid.host = self
        if switched || grid.revision != revision {
            grid.load(assets, revision: revision, selection: selection, startAtEnd: startAtEnd)
            if switched { grid.scrollToEnd() }
        }
        if grid.cellSize != cellSize { grid.resize(to: cellSize) }
        grid.sync(selection)
        if let reveal, reveal != grid.revealed {
            grid.revealed = reveal
            grid.reveal(reveal)
        }
    }

    static func dismantleNSView(_ scroll: NSScrollView, coordinator: ()) {
        (scroll.documentView as? PhotoGridView)?.teardown()
    }
}

/// Runs from the window's top edge, under the floating toolbar, and keeps
/// the toolbar's height as inset: the first photos rest below the toolbar's
/// controls and scroll under them. (Without it a short grid sat behind the
/// toolbar; with the system's automatic insets the photos never reached
/// the top edge.)
final class ToolbarInsetScrollView: NSScrollView {
    override var intrinsicContentSize: NSSize {
        NSSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric)
    }

    private var insetPending = false

    override func layout() {
        super.layout()
        guard !insetPending, let height = barHeight, abs(contentInsets.top - height) >= 0.5 else { return }
        insetPending = true
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.insetPending = false
            guard let height = self.barHeight, abs(self.contentInsets.top - height) >= 0.5 else { return }
            self.contentInsets = NSEdgeInsets(top: height, left: 0, bottom: 0, right: 0)
        }
    }

    private var barHeight: CGFloat? {
        guard let window, let content = window.contentView else { return nil }
        return max(0, content.bounds.height - window.contentLayoutRect.height).rounded()
    }
}
