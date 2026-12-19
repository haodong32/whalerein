// Pure screen-state machine for the Cloud sign-in and directory flow.

import Foundation

struct CloudState: Equatable, Sendable {
    var phase: CloudSignInPhase = .signedOut
    var directory: CloudDirectoryState = .idle
    /// True while the visible directory rows come from the latest successful
    /// read for the current account. A failed refresh may retain `.loaded`
    /// rows for display but clears this so Host actions cannot act on them.
    var directoryFresh = false
    /// A directory read is in flight without replacing visible data.
    var directoryRefreshing = false
    var errorCode: AppErrorCode?
    /// Core could not confirm the remote sign-out; it retries on the next call.
    var logoutPending = false
    /// The system authentication sheet is on screen.
    var authPresented = false
    /// The last attempt ended because the user cancelled the sheet.
    var wasCancelled = false
    /// The computer currently being connected through Core.
    var connectingHostId: String?

    var account: CloudAccount? { phase.account }
    var isSignedIn: Bool { phase.isSignedIn }
}

enum CloudEvent: Equatable, Sendable {
    case restoreStarted
    case restored(account: CloudAccount?, logoutPending: Bool)
    case restoreFailed(AppErrorCode)

    case signInStarted
    case authorizing
    case authSheetPresented
    case authSheetDismissed
    case signInCancelled
    case signInFailed(AppErrorCode)

    case completionStarted
    case completed(CloudAccount)
    case completionFailed(AppErrorCode)

    case directoryStarted
    case directoryLoaded([CloudDirectoryHost])
    case directoryFailed(AppErrorCode)

    case connectStarted(String)
    case connectFinished
    case connectFailed(AppErrorCode)

    case sessionVerified(CloudAccount)
    case sessionRevoked
    case signedOut(pending: Bool)
    case signedOutLocally(pending: Bool)
    case errorRaised(AppErrorCode)
}

enum CloudReduce {
    static func reduce(_ state: CloudState, _ event: CloudEvent) -> CloudState {
        var state = state
        switch event {
        case .restoreStarted:
            guard state.phase == .signedOut else { break }
            state.phase = .restoring
            state.directoryFresh = false
            state.directoryRefreshing = false

        case .restored(let account, let pending):
            state.logoutPending = pending
            state.phase = account.map(CloudSignInPhase.signedIn) ?? .signedOut
            state.directoryFresh = false
            state.directoryRefreshing = false
            if account == nil {
                state.directory = .idle
                state.connectingHostId = nil
            }

        case .restoreFailed(let code):
            state.phase = .signedOut
            state.directory = .idle
            state.directoryFresh = false
            state.directoryRefreshing = false
            state.errorCode = code
            state.connectingHostId = nil

        case .signInStarted:
            state.errorCode = nil
            state.wasCancelled = false
            state.phase = .starting
            state.authPresented = false
            state.directoryFresh = false
            state.connectingHostId = nil
            state.directoryRefreshing = false

        case .authorizing:
            state.phase = .authorizing
            state.authPresented = true

        case .authSheetPresented:
            state.authPresented = true

        case .authSheetDismissed:
            state.authPresented = false

        case .signInCancelled:
            state.phase = .signedOut
            state.authPresented = false
            state.wasCancelled = true
            state.errorCode = nil
            state.directoryFresh = false
            state.connectingHostId = nil
            state.directoryRefreshing = false

        case .signInFailed(let code):
            state.phase = .signedOut
            state.authPresented = false
            state.errorCode = code
            state.directoryFresh = false
            state.connectingHostId = nil
            state.directoryRefreshing = false

        case .completionStarted:
            state.phase = .completing

        case .completed(let account):
            state.phase = .signedIn(account)
            state.logoutPending = false
            state.errorCode = nil
            state.authPresented = false
            state.directoryFresh = false

        case .completionFailed(let code):
            state.phase = .signedOut
            state.directory = .idle
            state.directoryFresh = false
            state.errorCode = code
            state.connectingHostId = nil
            state.directoryRefreshing = false

        case .directoryStarted:
            guard state.phase.isSignedIn else { break }
            state.directoryRefreshing = true
            state.errorCode = nil
            if case .loaded = state.directory {} else if case .empty = state.directory {} else {
                state.directory = .loading
            }

        case .directoryLoaded(let hosts):
            guard state.phase.isSignedIn else { break }
            state.directoryFresh = true
            state.directoryRefreshing = false
            state.directory = hosts.isEmpty ? .empty : .loaded(hosts)
            state.errorCode = nil

        case .directoryFailed(let code):
            guard state.phase.isSignedIn else { break }
            state.directoryFresh = false
            state.directoryRefreshing = false
            if case .loaded = state.directory {
                state.errorCode = code
            } else if case .empty = state.directory {
                state.errorCode = code
            } else {
                state.directory = .unavailable(code)
            }

        case .connectStarted(let hostId):
            guard state.phase.isSignedIn, state.connectingHostId == nil else { break }
            state.connectingHostId = hostId
            state.errorCode = nil

        case .connectFinished:
            state.connectingHostId = nil

        case .connectFailed(let code):
            state.connectingHostId = nil
            state.errorCode = code

        case .sessionVerified(let account):
            guard state.phase.isSignedIn else { break }
            let previous = state.account
            state.phase = .signedIn(account)
            if previous != account {
                state.directoryFresh = false
            }

        case .sessionRevoked:
            state.logoutPending = true
            state.phase = .signedOut
            state.directory = .idle
            state.directoryFresh = false
            state.errorCode = .revoked
            state.authPresented = false
            state.connectingHostId = nil
            state.directoryRefreshing = false

        case .errorRaised(let code):
            state.errorCode = code
            state.authPresented = false
            state.directoryRefreshing = false
            state.connectingHostId = nil
            if case .loading = state.directory {
                state.directory = .unavailable(code)
            }

        case .signedOut(let pending), .signedOutLocally(let pending):
            state.logoutPending = pending
            state.phase = .signedOut
            state.directory = .idle
            state.directoryFresh = false
            state.errorCode = nil
            state.authPresented = false
            state.connectingHostId = nil
            state.directoryRefreshing = false
        }
        return state
    }
}
