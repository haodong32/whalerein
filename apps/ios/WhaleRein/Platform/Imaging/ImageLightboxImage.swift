// Decoded full-screen image page plus the add-only photo-library saver.
//
// The page asks `ImagePipeline` for a bounded full-size bitmap; a view never
// decodes an image file itself (architecture gate `image-io-boundary`). The
// saver is the only Photos-framework code: it never requests read access and
// maps the library outcome to `ImageLightboxSaveOutcome`.

import Photos
import SwiftUI
import UIKit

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

    @State private var decoded: UIImage?

    init(
        url: URL,
        pixelBudget: Int,
        onPixelSize: ((CGSize) -> Void)? = nil
    ) {
        self.url = url
        self.pixelBudget = pixelBudget
        self.onPixelSize = onPixelSize
        // A bitmap this app already decoded (inline row or a previous visit)
        // paints immediately; otherwise the task below decodes it.
        _decoded = State(
            initialValue: ImagePipeline.shared.cachedFullImage(at: url, maxPixel: pixelBudget)
        )
    }

    /// The bitmap to paint this frame.
    ///
    /// The state is seeded from the cache in `init`, but the cache can also fill
    /// between construction and a later render (the inline row decoded while the
    /// cover animated in), so every body evaluation re-checks the synchronous
    /// lookup before falling back to the spinner.
    private var resolvedImage: UIImage? {
        if let decoded { return decoded }
        #if DEBUG
        if let initialImage { return initialImage }
        #endif
        return ImagePipeline.shared.cachedFullImage(at: url, maxPixel: pixelBudget)
    }

    var body: some View {
        Group {
            if let image = resolvedImage {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFit()
                    .accessibilityHidden(true)
            } else {
                ProgressView()
                    .controlSize(.large)
                    .tint(.white)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: url) {
            // Keep any already-cached bitmap on screen during the zoom-in
            // transition so frame 0 never flashes a blank black canvas/spinner.
            if decoded == nil {
                decoded = ImagePipeline.shared.cachedFullImage(at: url, maxPixel: pixelBudget)
            }
            let image = await ImagePipeline.shared.fullImage(at: url, maxPixel: pixelBudget)
            guard !Task.isCancelled else { return }
            decoded = image
            if let image {
                onPixelSize?(image.size)
            }
        }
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
