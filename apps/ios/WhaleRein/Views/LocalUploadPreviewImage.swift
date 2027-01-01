// Aspect-fit preview of one staged local image.
//
// Like every attachment surface it asks `ImagePipeline` for a display-sized
// bitmap instead of decoding the file itself, so a pre-send preview never holds
// a full-resolution photo in memory.

import SwiftUI

struct LocalUploadPreviewImage: View {
    let url: URL
    var maxPointSize: CGFloat = 320

    @Environment(\.displayScale) private var displayScale
    @State private var loader: RetryingImageLoader?

    var body: some View {
        Group {
            if let image = loader?.image {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFit()
                    .accessibilityHidden(true)
            } else if loader?.phase == .failed {
                unavailable
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity, minHeight: 160)
                    .accessibilityHidden(true)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: maxPointSize)
        .background(Color(.secondarySystemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
        .task(id: url) {
            let loader = RetryingImageLoader(
                url: url,
                cached: {
                    ImagePipeline.shared.cachedImage(at: url, fitting: maxPointSize, scale: displayScale)
                },
                decode: {
                    await ImagePipeline.shared.displayImage(
                        at: url,
                        fitting: maxPointSize,
                        scale: displayScale
                    )
                }
            )
            self.loader = loader
            await loader.load()
        }
    }

    /// The decode returned nil twice (for example a purge-fenced decode and a
    /// vanished staging file): show an unavailable state with Retry instead of
    /// an indefinite spinner.
    private var unavailable: some View {
        VStack(spacing: 8) {
            Image(systemName: "photo")
                .font(.system(size: 28, weight: .regular))
                .foregroundStyle(.secondary)
            Text(verbatim: L10n.conversationImageUnavailable.string)
                .font(.caption)
                .foregroundStyle(.secondary)
            Button(L10n.conversationImageRetry.string) {
                guard let loader else { return }
                Task { await loader.load() }
            }
            .font(.caption.weight(.medium))
            .accessibilityIdentifier("composerPreview.retry")
        }
        .frame(maxWidth: .infinity, minHeight: 160)
    }
}
