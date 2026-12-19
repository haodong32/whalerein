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
    @State private var decoded: UIImage?

    var body: some View {
        Group {
            if let decoded {
                Image(uiImage: decoded)
                    .resizable()
                    .scaledToFill()
            } else {
                placeholder
            }
        }
        .frame(width: pointSize, height: pointSize)
        .clipShape(RoundedRectangle(cornerRadius: cornerRadius))
        .task(id: url) {
            decoded = nil
            let image = await ImagePipeline.shared.displayImage(
                at: url,
                fitting: pointSize,
                scale: displayScale
            )
            guard !Task.isCancelled else { return }
            decoded = image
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
