// Decoded full-screen image page plus the add-only photo-library saver.
//
// The page asks `ImagePipeline` for a bounded full-size bitmap; a view never
// decodes an image file itself (architecture gate `image-io-boundary`). The
// saver is the only Photos-framework code: it never requests read access and
// maps the library outcome to `ImageLightboxSaveOutcome`.

import Photos
import Observation
import SwiftUI
import UIKit

/// Load state for one asynchronous local image decode.
///
/// The view never decodes a file itself: it asks this loader, which owns the
/// one-or-more decode attempts and the loaded/failed state so an unavailable
/// bitmap can never leave the viewer on an indefinite spinner.
@MainActor
@Observable
final class RetryingImageLoader {
    enum Phase: Equatable {
        case loading
        case loaded
        case failed
    }

    let url: URL
    private(set) var image: UIImage?
    private(set) var phase: Phase = .loading

    private let cached: @Sendable () -> UIImage?
    private let decode: @Sendable () async -> UIImage?

    init(
        url: URL,
        cached: @escaping @Sendable () -> UIImage? = { nil },
        decode: @escaping @Sendable () async -> UIImage?
    ) {
        self.url = url
        self.cached = cached
        self.decode = decode
        self.image = cached()
    }

    func load() async {
        if image == nil {
            image = cached()
        }
        phase = .loading
        if let decoded = await decode() {
            guard !Task.isCancelled else { return }
            image = decoded
            phase = .loaded
            return
        }
        guard !Task.isCancelled else { return }
        // A process-wide purge (memory warning, identity exit) can fence the
        // decode this page started and make it return nil even though the file
        // is still valid. Retry once so a fenced page cannot be stuck.
        if let retried = await decode() {
            guard !Task.isCancelled else { return }
            image = retried
            phase = .loaded
            return
        }
        guard !Task.isCancelled else { return }
        // Keep any cached fallback already on screen; otherwise surface a real
        // failed state with Retry instead of an indefinite spinner.
        phase = .failed
    }
}

/// One full-screen page: decodes the verified local file through
/// `ImagePipeline` and reports the decoded pixel size back to the model.
struct ImageLightboxImage: View {
    let url: URL
    let pixelBudget: Int
    var onPixelSize: ((CGSize) -> Void)? = nil
    /// Debug-only deterministic bitmap for golden snapshots: the offscreen
    /// snapshot host renders before the asynchronous decode completes.
    #if DEBUG
    var initialImage: UIImage? = nil
    #endif

    @State private var loader: RetryingImageLoader

    init(
        url: URL,
        pixelBudget: Int,
        onPixelSize: ((CGSize) -> Void)? = nil
    ) {
        self.url = url
        self.pixelBudget = pixelBudget
        self.onPixelSize = onPixelSize
        _loader = State(initialValue: Self.makeLoader(url: url, pixelBudget: pixelBudget))
    }

    private static func makeLoader(url: URL, pixelBudget: Int) -> RetryingImageLoader {
        RetryingImageLoader(
            url: url,
            // A bitmap this app already decoded (inline row or a previous
            // visit) paints immediately; otherwise the task below decodes it.
            cached: { ImagePipeline.shared.cachedFullImage(at: url, maxPixel: pixelBudget) },
            decode: { await ImagePipeline.shared.fullImage(at: url, maxPixel: pixelBudget) }
        )
    }

    /// The bitmap to paint this frame.
    private var resolvedImage: UIImage? {
        if let image = loader.image { return image }
        #if DEBUG
        if let initialImage { return initialImage }
        #endif
        return nil
    }

    var body: some View {
        Group {
            if let image = resolvedImage {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFit()
                    .accessibilityHidden(true)
            } else if loader.phase == .failed {
                failureView
            } else {
                ProgressView()
                    .controlSize(.large)
                    .tint(.white)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: url) {
            if loader.url != url {
                loader = Self.makeLoader(url: url, pixelBudget: pixelBudget)
            }
            await loader.load()
        }
        .onChange(of: loader.phase) { _, phase in
            guard phase == .loaded, let image = loader.image else { return }
            onPixelSize?(image.size)
        }
    }

    /// A truthful unavailable state: the full decode returned nil twice and no
    /// cached bitmap is available to paint. Retry starts a fresh decode.
    private var failureView: some View {
        VStack(spacing: 12) {
            Image(systemName: "photo")
                .font(.system(size: 34, weight: .regular))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(verbatim: L10n.conversationImageUnavailable.string)
                .font(.subheadline)
                .foregroundStyle(.secondary)
            Button {
                Task { await loader.load() }
            } label: {
                Label(L10n.conversationImageRetry.string, systemImage: "arrow.clockwise")
                    .font(.subheadline.weight(.semibold))
            }
            .buttonStyle(.bordered)
            .tint(.white)
            .accessibilityIdentifier("imageLightbox.retry")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("imageLightbox.failed")
    }
}

/// Add-only photo-library writer. Requesting `.addOnly` never asks for read
/// access; a denied or restricted grant is reported so the viewer can offer
/// Settings guidance instead of failing silently.
enum ImageLightboxPhotoLibrary {
    static func save(_ url: URL) async -> ImageLightboxSaveOutcome {
        let status = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
        switch status {
        case .authorized, .limited:
            return await write(url)
        case .denied, .restricted, .notDetermined:
            return .permissionDenied
        @unknown default:
            return .failed
        }
    }

    private static func write(_ url: URL) async -> ImageLightboxSaveOutcome {
        do {
            try await PHPhotoLibrary.shared().performChanges {
                _ = PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: url)
            }
            return .saved
        } catch {
            return .failed
        }
    }
}
