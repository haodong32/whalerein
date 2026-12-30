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
    @State private var decoded: UIImage?

    var body: some View {
        Group {
            if let decoded {
                Image(uiImage: decoded)
                    .resizable()
                    .scaledToFit()
            } else {
                ProgressView()
                    .frame(maxWidth: .infinity, minHeight: 160)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: maxPointSize)
        .background(Color(.secondarySystemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
        .task(id: url) {
            decoded = nil
            let image = await ImagePipeline.shared.displayImage(
                at: url,
                fitting: maxPointSize,
                scale: displayScale
            )
            guard !Task.isCancelled else { return }
            decoded = image
        }
        .accessibilityHidden(true)
    }
}
