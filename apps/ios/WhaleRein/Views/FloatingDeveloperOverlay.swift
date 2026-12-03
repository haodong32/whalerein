import SwiftUI

/// Keeps developer context outside the app's layout and lets it be moved away
/// from content under inspection.
struct FloatingDeveloperOverlay<Badge: View>: ViewModifier {
    let bottomInset: CGFloat
    @ViewBuilder let badge: () -> Badge
    @State private var offset = CGSize.zero
    @GestureState private var translation = CGSize.zero

    func body(content: Content) -> some View {
        content.overlay {
            GeometryReader { geometry in
                badge()
                    .fixedSize()
                    .padding(8)
                    .offset(x: offset.width + translation.width, y: offset.height + translation.height)
                    .simultaneousGesture(
                        DragGesture(minimumDistance: 10)
                            .updating($translation) { value, state, _ in state = value.translation }
                            .onEnded { value in
                                offset.width = min(0, max(-max(0, geometry.size.width - 100), offset.width + value.translation.width))
                                offset.height = min(0, max(-max(0, geometry.size.height - bottomInset - 80), offset.height + value.translation.height))
                            }
                    )
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottomTrailing)
                    .padding(.bottom, bottomInset)
            }
        }
    }
}
