// Standalone pairing container presented as a sheet over the Cloud/welcome root,
// plus the one failure alert for an activation switch that fails after Core has
// already committed the pairing.
//
// The unpaired Standalone root renders the same flow inline
// (`StandalonePairingRootView`), so this modifier stays out of that mode. The
// Cloud-mode "switch first, then pair" confirmation prompt is superseded by the
// container itself, which holds a temporary Standalone bridge and never changes
// the persisted active instance before a completed pairing. That leaves exactly
// one alert on this branch instead of two stacked `.alert` modifiers competing
// for the same presentation slot.

import SwiftUI

struct StandalonePairingSheetModifier: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        let isPresented = runtime.presentation.showsStandalonePairing
            && !runtime.presentation.standalonePairingIsRoot
            && runtime.standaloneFlowSession != nil
        let switchError = runtime.standaloneSwitchError
        content
            .sheet(
                isPresented: Binding(
                    get: { isPresented },
                    set: { presented in
                        if !presented { Task { await runtime.cancelStandalonePairingFlow() } }
                    }
                )
            ) {
                if let session = runtime.standaloneFlowSession {
                    StandalonePairingFlowView(model: session.model) {
                        Task { await runtime.cancelStandalonePairingFlow() }
                    }
                    .interactiveDismissDisabled(session.model.isCompleted)
                    .modifier(RuntimeContextMarker(
                        environment: runtime.activeInstance?.environment,
                        isFixture: runtime.environment.usesFixtures
                    ))
                }
            }
            .alert(
                L10nKey.serviceSwitchFailedTitle.string,
                isPresented: Binding(
                    get: { switchError != nil },
                    set: { if !$0 { runtime.standaloneSwitchError = nil } }
                ),
                presenting: switchError
            ) { _ in
                Button(L10n.commonClose.key, role: .cancel) {
                    runtime.standaloneSwitchError = nil
                }
            } message: { error in
                Text(error.errorKey.key)
            }
    }
}
