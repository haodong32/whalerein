// Standalone pairing dispatch helpers on AppStateBridge.
//
// Core owns the pairing attempt and every projection of it: these helpers only
// forward the three user intents. The prompt, the loading flag and the typed
// terminal outcome all arrive on `ShellSnapshot.pairing`, so there is no waiter
// table, no polling and no second state machine in the shell.

import Foundation
import WhaleReinMobile

@MainActor
extension AppStateBridge {
    /// Submit one raw invitation URI.
    ///
    /// A malformed invitation is not thrown: Core publishes it as a typed
    /// terminal outcome in the shell projection, so the caller renders one
    /// projection instead of localizing a dispatch error. A thrown error means
    /// the intent itself was refused (an attempt is already running, or this is
    /// not a Standalone instance).
    func submitPairing(uri: String) async throws {
        #if DEBUG
        if let submitPairingOverride {
            try await submitPairingOverride(uri)
            return
        }
        #endif
        try await dispatch(.pairingSubmit(uri: uri))
    }

    /// Answer the confirmed prompt.
    ///
    /// The result (host confirmed, cancelled, timed out) is the projection's
    /// job; a refused decision is a stale intent the projection already
    /// supersedes, so it is dropped.
    func decidePairing(approved: Bool, expectedFingerprint: String?) async {
        await dispatchBestEffort(.pairingDecide(
            approved: approved,
            expectedFingerprint: expectedFingerprint
        ))
    }

    /// Abort the pending attempt.
    ///
    /// The terminal `cancelled` outcome and the cleared prompt arrive through
    /// the projection.
    func cancelPairing() async {
        await dispatchBestEffort(.pairingCancel)
    }
}
