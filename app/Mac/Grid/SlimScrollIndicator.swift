import AppKit
import SwiftUI

extension View {
    func slimScrollIndicator() -> some View {
        scrollIndicators(.never, axes: .vertical)
            .background { ScrollAnchor() }
    }
}

private struct ScrollAnchor: NSViewRepresentable {
    func makeNSView(context: Context) -> Anchor { Anchor() }
    func updateNSView(_ view: Anchor, context: Context) { view.scheduleInstall() }

    final class Anchor: NSView {
        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        private var scheduled = false
        private weak var installed: NSScrollView?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            installed = nil
            scheduleInstall()
        }

        override func layout() {
            super.layout()
            scheduleInstall()
        }

        // SwiftUI can still be resolving safe areas during layout. Defer
        // changes to the view hierarchy until that pass has completed.
        func scheduleInstall() {
            guard !scheduled, installed == nil, window != nil else { return }
            scheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.scheduled = false
                self.install()
            }
        }

        private func install() {
            guard window != nil, !bounds.isEmpty else { return }
            // Only match a scroll view in this pane, even in a split window.
            let center = NSPoint(x: bounds.midX, y: bounds.midY)
            func match(_ node: NSView) -> NSScrollView? {
                guard node !== self, node.bounds.contains(node.convert(center, from: self)) else { return nil }
                if let scroll = node as? NSScrollView { return scroll }
                for child in node.subviews {
                    if let scroll = match(child) { return scroll }
                }
                return nil
            }
            var parent = superview
            while let node = parent {
                if let scroll = match(node), scroll.documentView != nil {
                    installed = scroll
                    SlimScrollIndicator.attach(to: scroll)
                    return
                }
                parent = node.superview
            }
        }
    }
}

final class SlimScrollIndicator: NSView {
    private weak var scroll: NSScrollView?
    private var hovered = false
    private var drag: (mouse: CGFloat, origin: CGFloat)?
    private var hideTask: Task<Void, Never>?
    private var lastY: CGFloat = 0

    override var isFlipped: Bool { true }

    static func attach(to scroll: NSScrollView) {
        guard !scroll.subviews.contains(where: { $0 is SlimScrollIndicator }) else { return }
        let view = SlimScrollIndicator(frame: NSRect(x: scroll.bounds.width - 12, y: 0,
                                                    width: 12, height: scroll.bounds.height))
        view.scroll = scroll
        view.lastY = scroll.contentView.bounds.minY
        view.autoresizingMask = [.minXMargin, .height]
        view.alphaValue = 0
        scroll.addSubview(view)
        view.addTrackingArea(NSTrackingArea(rect: .zero, options: [.inVisibleRect, .mouseEnteredAndExited, .activeAlways],
                                            owner: view, userInfo: nil))
        scroll.contentView.postsBoundsChangedNotifications = true
        let center = NotificationCenter.default
        center.addObserver(view, selector: #selector(moved), name: NSView.boundsDidChangeNotification,
                           object: scroll.contentView)
        if let document = scroll.documentView {
            document.postsFrameChangedNotifications = true
            center.addObserver(view, selector: #selector(resized), name: NSView.frameDidChangeNotification,
                               object: document)
        }
    }

    private var geometry: (rect: CGRect, scale: CGFloat)? {
        guard let clip = scroll?.contentView, let doc = clip.documentView else { return nil }
        let inset = clip.contentInsets
        let visible = clip.bounds.height - inset.top - inset.bottom
        let overflow = doc.frame.height - visible
        let track = visible - 6
        guard overflow > 2, track > 24 else { return nil }
        let height = max(24, track * visible / doc.frame.height)
        let travel = track - height
        guard travel > 0 else { return nil }
        let fraction = min(1, max(0, (clip.bounds.minY + inset.top) / overflow))
        let width: CGFloat = hovered || drag != nil ? 5.5 : 3.5
        let rect = CGRect(x: bounds.maxX - width, y: inset.top + 3 + fraction * travel,
                          width: width, height: height)
        return (rect, overflow / travel)
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let rect = geometry?.rect else { return }
        NSColor.labelColor.withAlphaComponent(hovered || drag != nil ? 0.48 : 0.30).setFill()
        NSBezierPath(roundedRect: rect, xRadius: rect.width / 2, yRadius: rect.width / 2).fill()
    }

    @objc private func resized() { needsDisplay = true }

    @objc private func moved() {
        guard let y = scroll?.contentView.bounds.minY, y != lastY else { return }
        lastY = y
        reveal()
    }

    private func reveal() {
        needsDisplay = true
        hideTask?.cancel()
        alphaValue = 1
        guard !hovered, drag == nil else { return }
        hideTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(750))
            guard !Task.isCancelled, let self else { return }
            await NSAnimationContext.runAnimationGroup { context in
                context.duration = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion ? 0 : 0.28
                self.animator().alphaValue = 0
            }
        }
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard let rect = geometry?.rect, alphaValue > 0,
              rect.insetBy(dx: -4, dy: -6).contains(convert(point, from: superview)) else { return nil }
        return self
    }

    override func mouseEntered(with event: NSEvent) { hovered = true; reveal() }
    override func mouseExited(with event: NSEvent) { hovered = false; reveal() }

    override func mouseDown(with event: NSEvent) {
        guard let clip = scroll?.contentView else { return }
        drag = (convert(event.locationInWindow, from: nil).y, clip.bounds.minY)
        reveal()
    }

    override func mouseDragged(with event: NSEvent) {
        guard let drag, let scroll, let scale = geometry?.scale else { return }
        let clip = scroll.contentView
        var target = clip.bounds
        target.origin.y = drag.origin + (convert(event.locationInWindow, from: nil).y - drag.mouse) * scale
        clip.scroll(to: clip.constrainBoundsRect(target).origin)
        scroll.reflectScrolledClipView(clip)
    }

    override func mouseUp(with event: NSEvent) { drag = nil; reveal() }
}
