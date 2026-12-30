// Root-owned presentation state that must not outlive the identity or
// activation that produced it. RootView binds its sheets and fork surface here
// (instead of holding `@State`) so revocation, sign-out, device reset or an
// activation replacement can dismiss them with the same transition that resets
// the rest of the identity-scoped runtime state.
//
// Router-presented routes (settings, diagnostics, developer tools) keep their
// own lifecycle; only surfaces this root opened are owned here.

import Foundation
import Observation

/// Session-scoped management surface opened from the conversation title or list.
enum ConversationManagement: Identifiable {
    case details(hostId: String, sessionId: String)

    var id: String {
        switch self {
        case .details(let hostId, let sessionId): "details/\(hostId)/\(sessionId)"
        }
    }
}

/// One failed or uncertain fork awaiting Retry / Refresh.
struct ForkFailure: Identifiable {
    let id = UUID()
    let hostId: String
    let sessionId: String
    let message: String
}

@MainActor
@Observable
final class RootPresentation {
    /// Session Details sheet, if presented.
    var management: ConversationManagement?
    /// New-conversation sheet, if presented.
    var showsCreate = false
    /// Host captured when the create sheet was presented, so a Host switch or
    /// dismissal race cannot retarget the sheet's content.
    var createHostId: String?
    /// Fork progress banner and failure alert are root-owned presentation too;
    /// they must disappear with the identity/activation that started the fork.
    var forkingSessionId: String?
    var forkFailure: ForkFailure?
    /// Monotonic token identifying the fork presentation that currently owns
    /// the root surface. A navigation/dismissal or newer fork invalidates older
    /// in-flight completions so they cannot steal navigation or overwrite the
    /// active banner/failure.
    var forkPresentationToken: UInt64 = 0
    /// Standalone pairing container (scanner, drawers, fingerprint page). It owns
    /// an in-memory bridge when the app is on Cloud, so it must disappear with
    /// the identity that opened it.
    var showsStandalonePairing = false
    /// True when the pairing container *is* the root surface (an unpaired
    /// Standalone instance) instead of a sheet over the Cloud/welcome root. The
    /// two modes never present at the same time.
    var standalonePairingIsRoot = false

    /// Hide the pairing container without touching the session it renders.
    func dismissStandalonePairing() {
        showsStandalonePairing = false
        standalonePairingIsRoot = false
    }

    /// A newer root-owned surface now owns the user's attention. Invalidate any
    /// in-flight fork so its completion becomes a notice instead of navigating
    /// away, dismissing this surface, or raising a stale failure over it.
    func invalidateForkPresentation() {
        forkPresentationToken &+= 1
        forkingSessionId = nil
        forkFailure = nil
    }

    /// Drop every root-owned surface that belongs to the identity being torn
    /// down, including sheets, the fork banner and the fork failure alert.
    func dismissOwnedSheets(preservingStandalonePairing: Bool = false) {
        management = nil
        showsCreate = false
        createHostId = nil
        forkingSessionId = nil
        forkFailure = nil
        forkPresentationToken &+= 1
        if !preservingStandalonePairing {
            dismissStandalonePairing()
        }
    }
}
