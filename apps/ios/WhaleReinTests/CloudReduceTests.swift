// Cloud transitions: restore, system sheet, completion, directory and sign-out.

import XCTest
@testable import WhaleRein

final class CloudReduceTests: XCTestCase {
    private func account(_ email: String = "a@example.com") -> CloudAccount {
        CloudAccount(
            accountId: "acct-1",
            email: email,
            issuer: "issuer",
            subject: "subject",
            workspaceId: "workspace"
        )
    }

    private func host(_ id: String) -> CloudDirectoryHost {
        CloudDirectoryHost(
            hostId: id,
            displayName: id,
            enrolled: true,
            online: true,
            presence: "online",
            observation: "observed",
            enrollmentState: "enrolled",
            pairingEligible: true,
            deviceAccess: "ready",
            access: .authorized(online: true)
        )
    }

    func testRestoreWithNoAccountReturnsToSignedOut() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .restoreStarted)
        XCTAssertEqual(state.phase, .restoring)
        state = CloudReduce.reduce(state, .restored(account: nil, logoutPending: true))
        XCTAssertEqual(state.phase, .signedOut)
        XCTAssertTrue(state.logoutPending)
        XCTAssertEqual(state.directory, .idle)
    }

    func testSignInThroughTheSheet() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .signInStarted)
        XCTAssertEqual(state.phase, .starting)
        state = CloudReduce.reduce(state, .authorizing)
        XCTAssertEqual(state.phase, .authorizing)
        XCTAssertTrue(state.authPresented)
        state = CloudReduce.reduce(state, .completionStarted)
        XCTAssertEqual(state.phase, .completing)
        state = CloudReduce.reduce(state, .completed(account()))
        XCTAssertEqual(state.phase, .signedIn(account()))
        XCTAssertFalse(state.logoutPending)
        XCTAssertNil(state.errorCode)
        XCTAssertFalse(state.authPresented)
    }

    func testCompletionAndSignOutClearTheSystemSheetFlag() {
        var completing = CloudState()
        completing = CloudReduce.reduce(completing, .signInStarted)
        completing = CloudReduce.reduce(completing, .authorizing)
        XCTAssertTrue(completing.authPresented)
        completing = CloudReduce.reduce(completing, .completionStarted)
        completing = CloudReduce.reduce(completing, .completed(account()))
        XCTAssertFalse(completing.authPresented)

        var revoked = CloudState()
        revoked = CloudReduce.reduce(revoked, .signInStarted)
        revoked = CloudReduce.reduce(revoked, .authorizing)
        revoked = CloudReduce.reduce(revoked, .sessionRevoked)
        XCTAssertFalse(revoked.authPresented)

        var signedOut = CloudState()
        signedOut = CloudReduce.reduce(signedOut, .signInStarted)
        signedOut = CloudReduce.reduce(signedOut, .authorizing)
        signedOut = CloudReduce.reduce(signedOut, .signedOut(pending: true))
        XCTAssertFalse(signedOut.authPresented)
    }

    func testCancelIsDistinctFromFailure() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .signInStarted)
        state = CloudReduce.reduce(state, .signInCancelled)
        XCTAssertEqual(state.phase, .signedOut)
        XCTAssertTrue(state.wasCancelled)
        XCTAssertNil(state.errorCode)
        XCTAssertFalse(state.authPresented)

        state = CloudState()
        state = CloudReduce.reduce(state, .signInStarted)
        state = CloudReduce.reduce(state, .signInFailed(.unavailable))
        XCTAssertFalse(state.wasCancelled)
        XCTAssertEqual(state.errorCode, .unavailable)
    }

    func testDirectoryEmptyIsNotUnavailable() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .directoryFailed(.hostOffline))
        XCTAssertEqual(state.directory, .unavailable(.hostOffline))

        state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .directoryStarted)
        XCTAssertEqual(state.directory, .loading)
        state = CloudReduce.reduce(state, .directoryLoaded([]))
        XCTAssertEqual(state.directory, .empty)
        state = CloudReduce.reduce(state, .directoryLoaded([host("a")]))
        XCTAssertEqual(state.directory.hosts.map(\.hostId), ["a"])
    }

    func testDirectoryRefreshKeepsTheLoadedListOnFailure() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .directoryLoaded([host("a")]))
        state = CloudReduce.reduce(state, .directoryStarted)
        XCTAssertEqual(
            state.directory,
            .loaded([host("a")]),
            "a refresh must not replace a loaded directory with a full-screen loading row"
        )
        state = CloudReduce.reduce(state, .directoryFailed(.hostOffline))
        XCTAssertEqual(
            state.directory,
            .loaded([host("a")]),
            "a failed refresh must keep the last directory visible with its error"
        )
        XCTAssertEqual(state.errorCode, .hostOffline)
    }

    func testDirectoryFreshnessTracksAuthoritativeReadsAndAccountBoundaries() {
        var state = CloudState()
        XCTAssertFalse(state.directoryFresh)
        state = CloudReduce.reduce(state, .restoreStarted)
        XCTAssertFalse(state.directoryFresh)
        state = CloudReduce.reduce(state, .restored(account: account(), logoutPending: false))
        XCTAssertFalse(state.directoryFresh)
        state = CloudReduce.reduce(state, .directoryLoaded([host("a")]))
        XCTAssertTrue(state.directoryFresh)

        state = CloudReduce.reduce(state, .directoryStarted)
        XCTAssertTrue(
            state.directoryFresh,
            "a refresh keeps the last successful rows usable until the read settles"
        )
        state = CloudReduce.reduce(state, .directoryFailed(.hostOffline))
        XCTAssertEqual(state.directory, .loaded([host("a")]))
        XCTAssertFalse(
            state.directoryFresh,
            "a failed refresh retains rows for display but makes them unusable for Host actions"
        )
        state = CloudReduce.reduce(state, .directoryLoaded([host("b")]))
        XCTAssertTrue(state.directoryFresh)

        state = CloudReduce.reduce(state, .signedOut(pending: false))
        XCTAssertFalse(state.directoryFresh)

        var signingIn = CloudState()
        signingIn = CloudReduce.reduce(signingIn, .completed(account()))
        signingIn = CloudReduce.reduce(signingIn, .directoryLoaded([host("a")]))
        signingIn = CloudReduce.reduce(signingIn, .signInStarted)
        XCTAssertFalse(signingIn.directoryFresh)

        var restoreFailed = CloudState()
        restoreFailed = CloudReduce.reduce(restoreFailed, .completed(account()))
        restoreFailed = CloudReduce.reduce(restoreFailed, .directoryLoaded([host("a")]))
        restoreFailed = CloudReduce.reduce(restoreFailed, .restoreFailed(.hostOffline))
        XCTAssertFalse(restoreFailed.directoryFresh)

        let other = CloudAccount(
            accountId: "acct-2",
            email: "b@example.com",
            issuer: "issuer",
            subject: "subject",
            workspaceId: "workspace"
        )
        var accountChange = CloudState()
        accountChange = CloudReduce.reduce(accountChange, .completed(account()))
        accountChange = CloudReduce.reduce(accountChange, .directoryLoaded([host("a")]))
        accountChange = CloudReduce.reduce(accountChange, .sessionVerified(other))
        XCTAssertEqual(accountChange.phase, .signedIn(other))
        XCTAssertFalse(
            accountChange.directoryFresh,
            "rows from one account must not stay usable after the verified account changes"
        )

        var revoked = CloudState()
        revoked = CloudReduce.reduce(revoked, .completed(account()))
        revoked = CloudReduce.reduce(revoked, .directoryLoaded([host("a")]))
        revoked = CloudReduce.reduce(revoked, .sessionRevoked)
        XCTAssertFalse(revoked.directoryFresh)

        var localSignOut = CloudState()
        localSignOut = CloudReduce.reduce(localSignOut, .completed(account()))
        localSignOut = CloudReduce.reduce(localSignOut, .directoryLoaded([host("a")]))
        localSignOut = CloudReduce.reduce(localSignOut, .signedOutLocally(pending: false))
        XCTAssertFalse(localSignOut.directoryFresh)
    }

    func testAnErrorAfterSignOutClearsDirectoryProgress() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .directoryStarted)
        state = CloudReduce.reduce(state, .connectStarted("host-a"))
        XCTAssertTrue(state.directoryRefreshing)
        XCTAssertEqual(state.connectingHostId, "host-a")

        state = CloudReduce.reduce(state, .errorRaised(.unavailable))

        XCTAssertFalse(
            state.directoryRefreshing,
            "a failed sign-out invalidates the in-flight directory read and must not leave refresh progress stuck"
        )
        XCTAssertEqual(
            state.directory,
            .unavailable(.unavailable),
            "a sign-out failure must not leave the directory in a loading state whose read was discarded"
        )
        XCTAssertNil(
            state.connectingHostId,
            "a sign-out failure must clear the connect progress invalidated by its epoch bump"
        )
    }

    func testConnectingIsOneHostAtATime() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .connectStarted("a"))
        XCTAssertEqual(state.connectingHostId, "a")
        state = CloudReduce.reduce(state, .connectStarted("b"))
        XCTAssertEqual(state.connectingHostId, "a", "a second connect is ignored")
        state = CloudReduce.reduce(state, .connectFinished)
        XCTAssertNil(state.connectingHostId)
    }

    func testRevokedSessionClearsContentAndKeepsPendingSignOut() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .directoryLoaded([host("a")]))
        state = CloudReduce.reduce(state, .sessionRevoked)
        XCTAssertEqual(state.phase, .signedOut)
        XCTAssertEqual(state.directory, .idle)
        XCTAssertTrue(state.logoutPending)
        XCTAssertEqual(state.errorCode, .revoked)
    }

    func testSignOutRecordsPendingRemoteResult() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .completed(account()))
        state = CloudReduce.reduce(state, .signedOut(pending: true))
        XCTAssertEqual(state.phase, .signedOut)
        XCTAssertTrue(state.logoutPending)
        state = CloudReduce.reduce(state, .signedOutLocally(pending: false))
        XCTAssertFalse(state.logoutPending)
    }

    func testDirectoryLoadRequiresASignedInPhase() {
        var state = CloudState()
        state = CloudReduce.reduce(state, .directoryStarted)
        XCTAssertEqual(state.directory, .idle)
    }
}
