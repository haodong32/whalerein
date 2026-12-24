// Unpaired-Standalone root: the scan-first pairing container rendered inline.
//
// The runtime owns the temporary-or-active bridge and the activation commit;
// this view only asks the runtime to open the container, renders the flow model
// it returns, and routes Back to the Cloud side. When the container cannot open
// the root shows a retryable failure instead of an endless spinner.

import SwiftUI
import WhaleReinMobile

struct StandalonePairingRootView: View {
    let runtime: AppRuntime

    var body: some View {
        Group {
            if let session = runtime.standaloneFlowSession {
                StandalonePairingFlowView(model: session.model) {
                    Task { await runtime.cancelStandalonePairingRoot() }
                }
                .accessibilityIdentifier("standalone.root")
            } else if let error = runtime.standalonePairingRootError {
                failure(error)
            } else {
                ProgressView(L10n.conversationRestoring.key)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityIdentifier("standalone.root.loading")
            }
        }
        .task {
            // Idempotent: an already-open container (for example one opened by a
            // pairing deep link during launch) is reused instead of replaced.
            await runtime.openStandalonePairingRoot()
        }
    }

    private func failure(_ error: BootstrapError) -> some View {
        ContentUnavailableView {
            Label(
                L10n.standalonePairingTitle.key,
                systemImage: "exclamationmark.triangle"
            )
        } description: {
            Text(error.errorKey.key)
        } actions: {
            Button(L10n.commonRetry.key) {
                Task { await runtime.openStandalonePairingRoot() }
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("standalone.root.retry")
            // Never trap the user on the pairing root: the Cloud side stays
            // reachable even when the container itself cannot open.
            Button(L10n.standalonePairingUseCloud.key) {
                Task { await runtime.cancelStandalonePairingRoot() }
            }
            .accessibilityIdentifier("standalone.root.useCloud")
        }
        .accessibilityIdentifier("standalone.root.unavailable")
    }
}
