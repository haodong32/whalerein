// Value types for the Standalone pairing flow presentation.
//
// The flow model owns the shell duties; these values are its intents, its
// drawer identity and the terminal event the runtime reconciles. Kept beside
// the Cloud presentation types so the model file stays inside its budget.

import Foundation
import WhaleReinMobile

enum StandalonePairingDrawer: String, Equatable, Sendable, CaseIterable, Identifiable {
    case link
    case ca

    var id: String { rawValue }
}

/// Intents the flow needs from the shell. The runtime owns the temporary bridge,
/// the configuration document and the activation switch.
struct StandalonePairingFlowActions {
    var importCA: (String) async -> BootstrapError?
    var removeCA: () async -> BootstrapError?
}

/// One terminal pairing result the runtime has to reconcile: a confirmed Host
/// to commit, or an access failure that changes the root lifecycle.
enum StandalonePairingProjectionEvent: Equatable, Sendable {
    case completed(hostId: String)
    case failed(ErrorCode)
}
