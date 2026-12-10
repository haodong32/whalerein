// The switcher's inputs: AppStateBridge snapshot and shell intents.

import Foundation

struct SessionSwitcherModels {
    /// Authoritative Host status, host list, and session list snapshot from Core.
    let appState: AppStateBridge?
    /// The conversation currently on screen, if any.
    let currentConversation: SessionContext?
}

struct SessionSwitcherActions {
    var refresh: () async -> Void
    var selectHost: (String) async -> Void
    var selectSession: (SessionSummary) -> Void
    var openConversation: (String, SessionSummary) -> Void
    var close: () -> Void
}
