// The single restrained brand mark used at resting surfaces.

import SwiftUI

struct WhaleReinMarkView: View {
    var size: CGFloat = 44

    var body: some View {
        Image("WhaleReinMark")
            .renderingMode(.template)
            .resizable()
            .scaledToFit()
            .frame(width: size, height: size)
            .foregroundStyle(.tertiary)
            .accessibilityHidden(true)
    }
}
