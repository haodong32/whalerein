// Fork failure alert, extracted from `RootView.swift` to keep the view inside
// the file-size budget. Behaviour mirrors the previous inline alert.

import SwiftUI

struct ForkFailureAlert: ViewModifier {
    @Binding var failure: ForkFailure?
    let onRetry: (ForkFailure) -> Void
    let onRefresh: () -> Void

    func body(content: Content) -> some View {
        content.alert(
            L10nKey.conversationForkFailedTitle.string,
            isPresented: Binding(
                get: { failure != nil },
                set: { if !$0 { failure = nil } }
            ),
            presenting: failure
        ) { item in
            Button(L10nKey.commonRetry.string) {
                failure = nil
                onRetry(item)
            }
            Button(L10nKey.conversationForkRefresh.string) {
                failure = nil
                onRefresh()
            }
            Button(L10nKey.commonClose.string, role: .cancel) {
                failure = nil
            }
        } message: { item in
            Text(verbatim: item.message)
        }
    }
}
