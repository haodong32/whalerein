// The only view that renders a local image attachment.
//
// It asks `ImagePipeline` for a display-sized bitmap and keeps a quiet
// placeholder until the decode arrives, so a transcript scroll never blocks on
// ImageIO and never holds a full-resolution image.

import SwiftUI

struct AttachmentThumbnail: View {
    let url: URL
    var pointSize: CGFloat = 44
    var cornerRadius: CGFloat = 8

    @Environment(\.displayScale) private var displayScale
    @State private var loader: RetryingImageLoader?

    var body: some View {
        Group {
            if let image = loader?.image {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
            } else {
                placeholder
            }
        }
        .frame(width: pointSize, height: pointSize)
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius))
        .task(id: url) {
            let loader = RetryingImageLoader(
                url: url,
                cached: {
                    ImagePipeline.shared.cachedImage(at: url, fitting: pointSize, scale: displayScale)
                },
                decode: {
                    await ImagePipeline.shared.displayImage(
                        at: url,
                        fitting: pointSize,
                        scale: displayScale
                    )
                }
            )
            self.loader = loader
            await loader.load()
        }
        .accessibilityHidden(true)
    }

    private var placeholder: some View {
        Image(systemName: "photo")
            .font(.system(size: pointSize * 0.42))
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(.tertiarySystemFill))
    }
}
