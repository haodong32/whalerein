// New-conversation sheet content. The Host is captured when the toolbar opens
// the sheet; the runtime-owned presentation clears it on identity loss, and the
// completion lifecycle is validated by `RootFlowPresentation`.

import SwiftUI

struct SessionCreateSheetView: View {
    let app: AppRuntime

    private var flow: RootFlowPresentation {
        RootFlowPresentation(app: app)
    }

    var body: some View {
        if let hostId = app.presentation.createHostId ?? flow.createTargetHostId,
           let bridge = app.bridge {
            SessionCreateView(
                hostId: hostId,
                bridge: bridge,
                openConversation: { hostId, sessionId in
                    flow.openSession(hostId: hostId, sessionId: sessionId)
                },
                onRetainedResult: { hostId, sessionId in
                    flow.reportRetainedCreate(hostId: hostId, sessionId: sessionId)
                },
                lifecycle: flow.currentCreateLifecycle,
                lifecycleIsCurrent: { lifecycle in
                    flow.createLifecycleIsCurrent(lifecycle)
                }
            )
            .modifier(RuntimeContextMarker(runtime: app))
        }
    }
}
