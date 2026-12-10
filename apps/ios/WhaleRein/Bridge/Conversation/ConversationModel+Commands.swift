// Conversation command entry points. Command submission and settlement are
// decided by the shared Rust controller; the model forwards the user intent and
// reads the resulting snapshot.

import Foundation

@MainActor
extension ConversationModel {
    // MARK: - Commands

    /// Keep the original draft recoverable until its receipt settles, while
    /// the matching edit is represented by its outgoing bubble.
    var composerDraft: String {
        let isRepresented = optimisticMessages.values.contains {
            $0.draftEditID == draftEditID && $0.displayStatus != .failed
        }
        return isRepresented ? "" : draft
    }

    func send() async {
        await sendThroughBridge()
    }

    func stopRun() async {
        await stopThroughBridge()
    }
}