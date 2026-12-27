// Regressions for lost-exchange recovery and the cancellable sign-in phases.
//
// Core owns the native attempt, its PKCE/credential material and the OAuth
// state check, and keeps the pending attempt when an exchange outcome is
// unknown so `CloudAuthRecover` can resolve it. The shell must use that
// recovery path instead of reporting failure and starting over, and must not
// offer a Cancel action once the callback has been handed to Core for exchange.

import Foundation
import Testing
import AuthenticationServices
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud sign-in exchange recovery")
@MainActor
struct CloudSignInRecoveryTests {
    private let callback = URL(string: "whalerein://auth/callback?code=code-1&state=state-1")!

    private func makeModel(
        _ fake: ScriptedCloud
    ) -> (CloudSignInModel, FakeCloudAuthenticator) {
        let authenticator = FakeCloudAuthenticator()
        return (CloudTestFixtures.model(fake, authenticator: authenticator), authenticator)
    }

    private func attempt() -> CloudAuthAttemptInfo {
        CloudAuthAttemptInfo(
            url: "https://login.example.test/authorize?state=state-1",
            attemptId: "attempt-1"
        )
    }

    @Test("an unconfirmed exchange is recovered with the pending attempt credential")
    func lostExchangeRecoversAccount() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.timeout)
        fake.authRecoverResult = CloudTestFixtures.account
        let (cloud, _) = makeModel(fake)

        await cloud.signIn()
        await cloud.receiveCallback(callback)

        #expect(fake.authCompleteRequestCount == 1)
        #expect(
            fake.authRecoverRequestCount == 1,
            "a lost exchange must be recovered with Core's pending attempt credential"
        )
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.account == CloudTestFixtures.account)
        #expect(cloud.errorCode == nil)
        #expect(fake.hostsRequestCount == 1, "the recovered session loads the directory")
        #expect(cloud.directory.state == .empty)
    }

    @Test("an unconfirmed exchange whose recovery also fails keeps the pending attempt")
    func failedRecoveryKeepsAttempt() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.timeout)
        fake.authRecoverError = ShellError(.timeout)
        let (cloud, _) = makeModel(fake)

        await cloud.signIn()
        await cloud.receiveCallback(callback)

        #expect(fake.authRecoverRequestCount == 1)
        #expect(cloud.phase == .signedOut)
        #expect(cloud.errorCode == .timeout)
        #expect(
            cloud.projection.authAttempt?.attemptId == "attempt-1",
            "the pending credential must survive so a later recovery can still resolve it"
        )
        #expect(fake.hostsRequestCount == 0, "no directory is loaded without a session")
    }

    @Test("a definitive exchange rejection is not treated as a lost response")
    func rejectedExchangeIsNotRecovered() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.unauthorized)
        fake.authRecoverResult = CloudTestFixtures.account
        let (cloud, _) = makeModel(fake)

        await cloud.signIn()
        await cloud.receiveCallback(callback)

        #expect(fake.authRecoverRequestCount == 0)
        #expect(cloud.errorCode == .unauthorized)
        #expect(!cloud.phase.isSignedIn)
        #expect(cloud.projection.authAttempt == nil)
    }

    @Test("retrying sign-in recovers a pending attempt instead of replacing it")
    func retryRecoversPendingAttemptBeforeStarting() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.timeout)
        fake.authRecoverError = ShellError(.timeout)
        let (cloud, _) = makeModel(fake)
        await cloud.signIn()
        await cloud.receiveCallback(callback)
        #expect(cloud.errorCode == .timeout)
        #expect(fake.authRecoverRequestCount == 1)

        // Connectivity is back: the next sign-in intent resolves the retained
        // attempt before any new attempt could replace its credential.
        fake.authRecoverError = nil
        fake.authRecoverResult = CloudTestFixtures.account
        await cloud.signIn()

        #expect(fake.authRecoverRequestCount == 2)
        #expect(
            fake.authStartRequestCount == 1,
            "the retained attempt must be recovered instead of being replaced"
        )
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
        #expect(fake.hostsRequestCount == 1)
        #expect(cloud.directory.state == .empty)
    }

    @Test("an unrecoverable pending attempt does not block a fresh sign-in")
    func unrecoverableAttemptFallsThroughToFreshSignIn() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.timeout)
        fake.authRecoverError = ShellError(.unauthorized)
        let (cloud, _) = makeModel(fake)
        await cloud.signIn()
        await cloud.receiveCallback(callback)
        #expect(cloud.projection.authAttempt?.attemptId == "attempt-1")

        fake.authCompleteError = nil
        fake.authCompleteResult = CloudTestFixtures.account
        await cloud.signIn()

        #expect(fake.authRecoverRequestCount == 2)
        #expect(fake.authStartRequestCount == 2, "nothing was recoverable, so a fresh attempt starts")
        #expect(cloud.phase == .authorizing)
        await cloud.receiveCallback(callback)
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
    }

    @Test("cancelling after the callback is handed to Core keeps the exchange and loads the directory")
    func cancelDuringExchangeKeepsCompletion() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteResult = CloudTestFixtures.account
        fake.authCompleteGateEnabled = true
        let (cloud, _) = makeModel(fake)
        await cloud.signIn()
        #expect(cloud.phase == .authorizing)

        let completion = Task { await cloud.receiveCallback(callback) }
        await fake.waitForAuthCompleteStart()
        #expect(cloud.phase == .completing)

        // A Cancel tap while the exchange is in flight must not abandon the
        // callback: the exchange is already Core's, and completion owns the
        // signed-in directory load.
        await cloud.cancelSignIn()
        #expect(!cloud.wasCancelled)
        #expect(fake.authCancelCount == 0)
        #expect(cloud.phase == .completing)

        fake.releaseAuthComplete()
        await completion.value

        #expect(fake.authCompleteRequestCount == 1)
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
        #expect(fake.hostsRequestCount == 1, "completion must still load the signed-in directory")
        #expect(cloud.directory.state == .empty)
    }

    @Test("cancelling while the provider sheet is open still cancels the attempt")
    func cancelWhileAwaitingCallbackCancelsAttempt() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        let (cloud, _) = makeModel(fake)
        await cloud.signIn()
        #expect(cloud.phase == .authorizing)

        await cloud.cancelSignIn()

        #expect(cloud.wasCancelled)
        #expect(fake.authCancelCount == 1)
        #expect(cloud.phase == .signedOut)
        #expect(cloud.errorCode == nil)
    }

    @Test("cancelling while sign-in is starting ignores a subsequent start failure")
    func cancelWhileStartingIgnoresSubsequentStartFailure() async throws {
        let fake = ScriptedCloud()
        fake.authStartGateEnabled = true
        let (cloud, _) = makeModel(fake)

        let signInTask = Task { await cloud.signIn() }
        await fake.waitForAuthStart()
        #expect(cloud.phase == .starting)

        await cloud.cancelSignIn()
        #expect(cloud.wasCancelled)
        #expect(cloud.errorCode == nil)
        #expect(cloud.phase == .signedOut)

        // Start now fails with .unavailable; the concurrent cancel must not be
        // overwritten with an error code.
        fake.releaseAuthStart()
        await signInTask.value

        #expect(cloud.wasCancelled)
        #expect(cloud.errorCode == nil)
        #expect(cloud.phase == .signedOut)
    }

    @Test("a cancelled sheet's late completion cannot cancel a newer sign-in attempt")
    func staleSheetCompletionAfterCancelDoesNotSettleNewAttempt() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        let (cloud, authenticator) = makeModel(fake)

        await cloud.signIn()
        let firstAttemptCompletion = try #require(authenticator.completions.first)
        await cloud.cancelSignIn()
        #expect(cloud.wasCancelled)

        // The user retries while the cancelled system sheet's completion is
        // still in flight; Core now holds a newer pending attempt.
        fake.authStartResult = CloudAuthAttemptInfo(
            url: "https://login.example.test/authorize?state=state-2",
            attemptId: "attempt-2"
        )
        await cloud.signIn()
        #expect(cloud.phase == .authorizing)

        // `ASWebAuthenticationSession.cancel()` reports `canceledLogin` to the
        // old session's completion asynchronously. It belongs to attempt 1 and
        // must not touch attempt 2.
        firstAttemptCompletion(
            nil,
            NSError(
                domain: ASWebAuthenticationSessionErrorDomain,
                code: ASWebAuthenticationSessionError.canceledLogin.rawValue
            )
        )
        await waitUntil(attempts: 50) {
            fake.authCancelCount > 1 || cloud.phase != .authorizing
        }

        #expect(
            cloud.phase == .authorizing,
            "the late completion of the cancelled sheet must not settle the new attempt"
        )
        #expect(!cloud.wasCancelled)
        #expect(
            fake.authCancelCount == 1,
            "only the explicit cancel may cancel a Core attempt"
        )

        // The live attempt is still the one the system sheet can complete.
        fake.authCompleteResult = CloudTestFixtures.account
        let callback = try #require(
            URL(string: "whalerein://auth/callback?code=code-2&state=state-2")
        )
        authenticator.finish(callbackURL: callback)
        await waitUntil { cloud.phase.isSignedIn }
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
    }

    @Test("an app callback naming a different OAuth state cannot cancel the live attempt")
    func foreignStateAppCallbackDoesNotCancelLiveAttempt() async throws {
        let fake = ScriptedCloud()
        fake.authStartResult = attempt()
        fake.authCompleteError = ShellError(.unauthorized)
        let (cloud, authenticator) = makeModel(fake)

        await cloud.signIn()
        #expect(cloud.phase == .authorizing)
        #expect(authenticator.cancelCount == 0)

        // A callback from an older attempt (or a foreign link) reaches the app
        // URL handler while the current attempt's sheet is still authorizing.
        // Core owns the OAuth state check and would reject it, but the shell
        // must not cancel the live sheet or consume the callback for it.
        let foreign = try #require(
            URL(string: "whalerein://auth/callback?code=code-old&state=state-old")
        )
        await cloud.receiveCallback(foreign)

        #expect(cloud.phase == .authorizing, "the live attempt must keep its sheet")
        #expect(cloud.errorCode == nil)
        #expect(cloud.authPresented, "the live sheet stays presented")
        #expect(fake.authCompleteRequestCount == 0, "a foreign callback is not forwarded")
        #expect(authenticator.cancelCount == 0, "the live sheet must not be cancelled")

        // The callback naming the live attempt still completes the sign-in.
        fake.authCompleteError = nil
        fake.authCompleteResult = CloudTestFixtures.account
        await cloud.receiveCallback(callback)
        #expect(fake.authCompleteRequestCount == 1)
        #expect(cloud.phase.isSignedIn)
        #expect(cloud.errorCode == nil)
        #expect(fake.hostsRequestCount == 1)
    }

    @Test("the Cloud callback parser accepts the registered route and rejects foreign links")
    func callbackRouteMatching() throws {
        #expect(CloudSignInModel.isCloudCallback(callback))
        #expect(CloudSignInModel.isCloudCallback(URL(string: "WHALEREIN://AUTH/callback?code=x")!))
        #expect(!CloudSignInModel.isCloudCallback(URL(string: "whalerein://pair?invite=x")!))
        #expect(!CloudSignInModel.isCloudCallback(URL(string: "whalerein://auth/other?code=x")!))
        #expect(!CloudSignInModel.isCloudCallback(URL(string: "https://auth/callback?code=x")!))
        #expect(!CloudSignInModel.isCloudCallback(URL(string: "whalerein://auth/callbackx?code=x")!))
    }

    private func waitUntil(
        attempts: Int = 100,
        _ condition: @MainActor () -> Bool
    ) async {
        for _ in 0..<attempts {
            if condition() { return }
            await Task.yield()
            try? await Task.sleep(for: .milliseconds(10))
        }
    }
}
