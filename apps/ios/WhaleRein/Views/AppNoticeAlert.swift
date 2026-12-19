// One-shot runtime notice: a retained create/fork result that arrived after its
// surface left, or an invitation link dropped by a successful pairing. Kept in
// its own file so `RootView.swift` stays inside the view-size budget.

import SwiftUI

struct AppNoticeAlert: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        content.alert(
            title,
            isPresented: Binding(
                get: { runtime.notice != nil },
                set: { if !$0 { runtime.dismissNotice() } }
            ),
            presenting: runtime.notice
        ) { notice in
            if case .sessionCreated = notice {
                Button(L10nKey.commonOpen.string) { runtime.openNoticeSession() }
            }
            Button(L10nKey.commonClose.string, role: .cancel) { runtime.dismissNotice() }
        } message: { notice in
            Text(verbatim: message(notice))
        }
    }

    private var title: String {
        switch runtime.notice {
        case .pairingLinkDiscarded:
            return L10nKey.pairingDiscardedTitle.string
        case .sessionCreated:
            return L10nKey.noticeSessionCreatedTitle.string
        case nil:
            return ""
        }
    }

    private func message(_ notice: AppNotice) -> String {
        switch notice {
        case .pairingLinkDiscarded:
            return L10nKey.pairingDiscardedMessage.string
        case .sessionCreated:
            return L10nKey.noticeSessionCreatedMessage.string
        }
    }
}
