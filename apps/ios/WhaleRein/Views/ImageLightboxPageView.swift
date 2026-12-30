// One lightbox page image plus the Debug-only fixed-bitmap seam used by goldens.

import SwiftUI
import UIKit

/// Page image plus the Debug-only fixed-bitmap seam used by goldens.
struct ImageLightboxPage: View {
    let url: URL
    let pixelBudget: Int
    let debugImage: UIImage?
    var onPixelSize: ((CGSize) -> Void)? = nil

    var body: some View {
        if let debugImage {
            Image(uiImage: debugImage)
                .resizable()
                .scaledToFit()
                .accessibilityHidden(true)
                .onAppear { onPixelSize?(debugImage.size) }
        } else {
            ImageLightboxImage(
                url: url,
                pixelBudget: pixelBudget,
                onPixelSize: onPixelSize
            )
        }
    }
}
