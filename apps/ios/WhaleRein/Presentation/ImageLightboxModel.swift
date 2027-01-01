// Presentation state for the native full-screen image viewer.
//
// The model owns every decision the viewer makes: paging clamp, zoom clamp,
// the double-tap target, the drag-dismiss threshold, which files can be
// shared, the save pipeline state machine and the accessibility strings. The
// Photos framework is injected as a save closure, so the model is testable
// without the photo library. The view only renders this state and forwards
// gestures.

import Foundation
import Observation

/// One image the viewer can page through: a verified local file plus the
/// metadata shown underneath it.
struct ImageLightboxItem: Hashable, Identifiable, Sendable {
    let url: URL
    let name: String
    let byteSize: UInt64
    var pixelWidth: Int? = nil
    var pixelHeight: Int? = nil
    var sourceIndex: Int? = nil

    /// Stable identity for `ForEach`/paging; the verified file URL is unique
    /// per occurrence.
    var id: String { url.absoluteString }
}

/// One viewer presentation. Bundling items and the initial page into a single
/// identity keeps a rebuild of the presenting row from initializing the viewer
/// with an empty page list.
struct ImageLightboxPresentation: Identifiable, Equatable {
    let id = UUID()
    let items: [ImageLightboxItem]
    let index: Int
}

/// What the photo library reported for one save attempt. `permissionDenied`
/// covers both denied and restricted access, so the viewer can offer Settings
/// guidance instead of a generic failure.
enum ImageLightboxSaveOutcome: Equatable, Sendable {
    case saved
    case failed
    case permissionDenied
}

@MainActor
@Observable
final class ImageLightboxModel {
    /// The save pipeline state machine. `saving` is observable so the view can
    /// swap the save control for a progress indicator.
    enum SaveState: Equatable, Sendable {
        case idle
        case saving
        case saved
        case failed
        case permissionDenied
    }

    enum DragDismissDecision: Equatable, Sendable {
        case dismiss
        case cancel
    }

    static let minZoom: Double = 1
    static let maxZoom: Double = 4
    /// Double-tapping an unzoomed image zooms to this factor; double-tapping a
    /// zoomed image returns to 1x.
    static let doubleTapZoom: Double = 2.5
    /// Downward drag distance that commits the dismiss.
    static let dismissTranslationThreshold: CGFloat = 120
    /// Downward fling velocity that commits the dismiss even under the
    /// distance threshold.
    static let dismissVelocityThreshold: CGFloat = 900

    private(set) var items: [ImageLightboxItem]
    private let fileExists: @Sendable (URL) -> Bool
    private let saveImage: @Sendable (URL) async -> ImageLightboxSaveOutcome

    /// Current page. Mutated through `select(_:)`, which clamps into range and
    /// resets zoom and the transient save state.
    private(set) var index: Int = 0
    private(set) var zoomScale: Double = ImageLightboxModel.minZoom
    private(set) var saveState: SaveState = .idle

    init(
        items: [ImageLightboxItem],
        initialIndex: Int = 0,
        fileExists: @escaping @Sendable (URL) -> Bool = {
            FileManager.default.fileExists(atPath: $0.path)
        },
        save: @escaping @Sendable (URL) async -> ImageLightboxSaveOutcome
    ) {
        self.items = items
        self.index = Self.clampedIndex(initialIndex, count: items.count)
        self.fileExists = fileExists
        self.saveImage = save
    }

    // MARK: - Items and paging

    var current: ImageLightboxItem? {
        items.indices.contains(index) ? items[index] : nil
    }

    var canPageForward: Bool { index + 1 < items.count }
    var canPageBackward: Bool { index > 0 }

    func select(_ newIndex: Int) {
        let clamped = Self.clampedIndex(newIndex, count: items.count)
        guard clamped != index else { return }
        index = clamped
        zoomScale = Self.minZoom
        saveState = .idle
    }

    func pageForward() { select(index + 1) }
    func pageBackward() { select(index - 1) }

    static func clampedIndex(_ raw: Int, count: Int) -> Int {
        guard count > 0 else { return 0 }
        return min(max(raw, 0), count - 1)
    }

    // MARK: - Zoom

    static func clampedZoom(_ raw: Double) -> Double {
        guard raw.isFinite else { return raw > 0 ? maxZoom : minZoom }
        return min(max(raw, minZoom), maxZoom)
    }

    static func doubleTapTarget(for zoom: Double) -> Double {
        zoom <= minZoom + 0.001 ? doubleTapZoom : minZoom
    }

    func setZoom(_ value: Double) {
        zoomScale = Self.clampedZoom(value)
    }

    func magnify(by factor: Double) {
        setZoom(zoomScale * factor)
    }

    func doubleTapTarget() -> Double {
        Self.doubleTapTarget(for: zoomScale)
    }

    func toggleZoom() {
        setZoom(doubleTapTarget())
    }

    func resetZoom() {
        zoomScale = Self.minZoom
    }

    // MARK: - Drag to dismiss

    /// A pinched-in image owns its own pan, so only an unzoomed page starts a
    /// dismiss drag.
    var canDragDismiss: Bool { zoomScale <= Self.minZoom }

    static func dragProgress(translation: CGSize) -> Double {
        let distance = max(translation.height, 0)
        let budget = dismissTranslationThreshold * 2
        guard budget > 0 else { return 0 }
        return Double(min(distance / budget, 1))
    }

    static func dragDismissDecision(
        translation: CGSize,
        velocity: CGSize
    ) -> DragDismissDecision {
        guard translation.height > 0 else { return .cancel }
        if translation.height >= dismissTranslationThreshold { return .dismiss }
        if velocity.height >= dismissVelocityThreshold { return .dismiss }
        return .cancel
    }

    func dragProgress(translation: CGSize) -> Double {
        Self.dragProgress(translation: translation)
    }

    func dragDismissDecision(translation: CGSize, velocity: CGSize) -> DragDismissDecision {
        Self.dragDismissDecision(translation: translation, velocity: velocity)
    }

    // MARK: - Share

    /// Share URLs for the current page, but only while the verified local file
    /// still exists: a transfer can be cleaned up while the viewer is open.
    var shareItems: [URL] {
        guard let current, fileExists(current.url) else { return [] }
        return [current.url]
    }

    // MARK: - Save to photo library

    var isSaving: Bool { saveState == .saving }

    var canSave: Bool {
        guard saveState != .saving, let current else { return false }
        return fileExists(current.url)
    }

    static func saveState(for outcome: ImageLightboxSaveOutcome) -> SaveState {
        switch outcome {
        case .saved: return .saved
        case .failed: return .failed
        case .permissionDenied: return .permissionDenied
        }
    }

    /// Runs one save attempt through the injected photo-library closure. The
    /// page is captured so a result that arrives after paging cannot paint the
    /// new page with the previous page's outcome.
    func save() async {
        guard let current, fileExists(current.url), saveState != .saving else { return }
        let savingIndex = index
        saveState = .saving
        let outcome = await saveImage(current.url)
        guard index == savingIndex else { return }
        saveState = Self.saveState(for: outcome)
    }

    func resetSaveState() {
        guard saveState != .saving else { return }
        saveState = .idle
    }

    // MARK: - Metadata

    /// Low-key metadata under the image: file name, pixel dimensions when
    /// known, and the byte size. Empty strings are skipped so the viewer never
    /// renders a blank line.
    func metadataLines(for target: Int? = nil) -> [String] {
        let resolved = target ?? index
        guard items.indices.contains(resolved) else { return [] }
        let item = items[resolved]
        var lines: [String] = []
        if !item.name.isEmpty { lines.append(item.name) }
        if let width = item.pixelWidth, let height = item.pixelHeight, width > 0, height > 0 {
            lines.append(String(
                format: L10n.conversationImageLightboxDimensions.string,
                Int64(width),
                Int64(height)
            ))
        }
        if item.byteSize > 0 {
            lines.append(ByteCountFormatter.string(
                fromByteCount: Int64(item.byteSize),
                countStyle: .file
            ))
        }
        return lines
    }

    /// Fills in missing pixel dimensions once the page image has decoded. The
    /// view reports the decoded bitmap size, which is bounded to the display
    /// pixel budget and can be smaller than the source file; dimensions Core
    /// already supplied are authoritative and are never overwritten. The model
    /// stays free of UIKit.
    func recordPixelSize(width: Int, height: Int, at target: Int) {
        guard items.indices.contains(target), width > 0, height > 0 else { return }
        guard items[target].pixelWidth == nil, items[target].pixelHeight == nil else { return }
        items[target].pixelWidth = width
        items[target].pixelHeight = height
    }

    // MARK: - Accessibility strings

    var pageLabel: String {
        let total = items.count
        let currentNumber = total == 0 ? 0 : min(index + 1, total)
        return String(
            format: L10n.conversationImageLightboxPage.string,
            Int64(currentNumber),
            Int64(total)
        )
    }

    var imageAccessibilityLabel: String { L10n.conversationImageLightboxImageLabel.string }
    var closeAccessibilityLabel: String { L10n.conversationImageLightboxClose.string }
    var saveAccessibilityLabel: String { L10n.conversationImageLightboxSave.string }
    var shareAccessibilityLabel: String { L10n.conversationImageLightboxShare.string }
    var dismissHint: String { L10n.conversationImageLightboxDismissHint.string }
    var permissionDeniedMessage: String { L10n.conversationImageLightboxPermissionDenied.string }
    var openSettingsLabel: String { L10n.conversationImageLightboxOpenSettings.string }

    /// The transient status line under the controls, or `nil` while idle.
    var saveStatusMessage: String? {
        switch saveState {
        case .idle, .saving:
            return nil
        case .saved:
            return L10n.conversationImageLightboxSaved.string
        case .failed:
            return L10n.conversationImageLightboxSaveFailed.string
        case .permissionDenied:
            return permissionDeniedMessage
        }
    }
}
