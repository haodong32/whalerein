// Session Details sheet content. It carries identity-scoped session data, so
// the runtime clears `presentation.management` when the identity that opened it
// goes away (revocation, sign-out, device reset).

import SwiftUI

struct SessionDetailsSheetView: View {
    let item: ConversationManagement
    let app: AppRuntime

    var body: some View {
        if let bridge = app.bridge {
            Group {
                switch item {
                case .details(let hostId, let sessionId):
                    SessionDetailsView(
                        hostId: hostId,
                        sessionId: sessionId,
                        bridge: bridge,
                        cached: app.isCachedConversation(hostId: hostId, sessionId: sessionId)
                    )
                }
            }
            .modifier(RuntimeContextMarker(runtime: app))
        }
    }
}
