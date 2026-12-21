// Golden snapshots for bucket `01-root`: the root-level blocking screens, the
// conversation-root placeholder, the privacy shield and the root chrome
// overlays.
//
// Every snapshot renders a production view. The root surfaces take an
// `AppRuntime`; `RootBucketFixtures` builds the thin shell from the in-memory
// fixture configuration and assigns only the state field the view reads, so no
// live Core bridge, Keychain or scenario loop is involved. Two `RootView`
// branches (`.restoring` and `.unavailable`) are private inline views, so those
// two snapshots render the production `RootView` itself.
//
// Alerts (`ForkFailureAlert`, `AppNoticeAlert`, `StandalonePairingPromptModifier`)
// are SwiftUI `.alert` presentations: the modifier body contains only the
// presentation request, so the harness cannot render their content from a view
// tree. They are reported as gaps instead of snapshotting an empty host view.

import SwiftUI
import WhaleReinMobile
import XCTest

@testable import WhaleRein

// MARK: - Root blocking screens (RootView.rootContent)

@MainActor
final class RootBlockingScreenSnapshots: XCTestCase {
    /// `RootView` reads `@Environment(\.scenePhase)` and shields its content
    /// whenever the scene is not active. The offscreen snapshot host is not
    /// attached to a UIWindowScene, so the environment reports `.inactive` and
    /// every root render would be covered by `PrivacyShieldView`. Pinning the
    /// environment to `.active` reproduces the foreground state the root
    /// screens are designed for; the shield itself has its own snapshots.
    private func foregroundRoot(_ runtime: AppRuntime) -> some View {
        RootView(runtime: runtime)
            .environment(\.scenePhase, .active)
    }

    /// `.restoring`: brand mark, progress and the restoring copy.
    func test_rootRestoring() throws {
        let runtime = try RootBucketFixtures.restoringRuntime()
        assertSnapshotView(
            foregroundRoot(runtime),
            bucket: .root,
            kind: .screen,
            component: "root-view",
            state: "restoring",
            settle: .none
        )
    }

    /// `.unavailable(code)` on a Cloud instance: Cloud title + `icloud.slash`.
    func test_rootUnavailableCloud() {
        let runtime = RootBucketFixtures.runtime(
            activeInstance: .cloudProduction,
            bootstrapError: .configuration
        )
        assertSnapshotView(
            foregroundRoot(runtime),
            bucket: .root,
            kind: .screen,
            component: "root-view",
            state: "unavailable-cloud"
        )
    }

    /// `.unavailable(code)` on a Standalone instance: app title + warning icon.
    func test_rootUnavailableStandalone() {
        let runtime = RootBucketFixtures.runtime(
            activeInstance: .standalone,
            bootstrapError: .configuration
        )
        assertSnapshotView(
            foregroundRoot(runtime),
            bucket: .root,
            kind: .screen,
            component: "root-view",
            state: "unavailable-standalone"
        )
    }

    /// `.upgradeRequired`: RootView routes this to `ConversationRootPlaceholderView`.
    func test_rootUpgradeRequired() {
        let runtime = RootBucketFixtures.state(
            .upgradeRequired(.protocolVersionIncompatible)
        )
        assertSnapshotView(
            foregroundRoot(runtime),
            bucket: .root,
            kind: .screen,
            component: "root-view",
            state: "upgrade-required"
        )
    }

    // MARK: Revoked device

    /// `.revoked` on Standalone: Pair plus destructive Forget.
    func test_revokedStandalonePair() {
        let runtime = RootBucketFixtures.revokedRuntime(activeInstance: .standalone)
        assertSnapshotView(
            RevokedDeviceView(app: runtime),
            bucket: .root,
            kind: .screen,
            component: "revoked-device",
            state: "standalone-pair"
        )
    }

    /// `.revoked` on Cloud: no Pair action, only Forget.
    func test_revokedCloudNonPair() {
        let runtime = RootBucketFixtures.revokedRuntime(activeInstance: .cloudProduction)
        assertSnapshotView(
            RevokedDeviceView(app: runtime),
            bucket: .root,
            kind: .screen,
            component: "revoked-device",
            state: "cloud-non-pair"
        )
    }

    /// `.revoked` with a failed Forget: red inline error under the actions.
    func test_revokedForgetFailure() {
        let runtime = RootBucketFixtures.revokedRuntime(
            activeInstance: .standalone,
            forgetError: .unavailable
        )
        assertSnapshotView(
            RevokedDeviceView(app: runtime),
            bucket: .root,
            kind: .screen,
            component: "revoked-device",
            state: "forget-failure"
        )
    }

    // MARK: Keychain locked

    /// `.keychainLocked`: `KeychainLockedView` guidance and Retry.
    func test_keychainLocked() {
        let runtime = RootBucketFixtures.runtime()
        assertSnapshotView(
            KeychainLockedView(app: runtime),
            bucket: .root,
            kind: .screen,
            component: "keychain-locked",
            state: "cold-launch"
        )
    }

    // MARK: Variant sample

    func test_revokedStandalonePair_dark() {
        let runtime = RootBucketFixtures.revokedRuntime(activeInstance: .standalone)
        assertSnapshotView(
            RevokedDeviceView(app: runtime),
            bucket: .root,
            kind: .screen,
            component: "revoked-device",
            state: "standalone-pair",
            variant: .dark
        )
    }
}

// MARK: - Conversation root placeholder

@MainActor
final class ConversationRootPlaceholderSnapshots: XCTestCase {
    /// The placeholder lives in the split-view detail column in production, so
    /// the fixtures wrap it in a `NavigationStack` to keep the inline title.
    private func placeholderScreen(_ runtime: AppRuntime) -> some View {
        NavigationStack {
            ConversationRootPlaceholderView(app: runtime)
        }
    }

    func test_restoring() {
        let runtime = RootBucketFixtures.state(.restoring)
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "restoring"
        )
    }

    /// `.empty(.noHosts)` on Standalone: Add Host plus Retry.
    func test_emptyNoHostsStandalone() {
        let runtime = RootBucketFixtures.state(.empty(.noHosts))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "empty-no-hosts-standalone"
        )
    }

    /// `.empty(.noHosts)` on Cloud: cloud copy, Retry only.
    func test_emptyNoHostsCloud() {
        let runtime = RootBucketFixtures.state(.empty(.noHosts), activeInstance: .cloudProduction)
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "empty-no-hosts-cloud"
        )
    }

    /// `.empty(.noSessions)`.
    func test_emptyNoSessions() {
        let runtime = RootBucketFixtures.state(.empty(.noSessions))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "empty-no-sessions"
        )
    }

    /// `.failed(.quotaExhausted)`: hourglass icon and quota wording.
    func test_failedQuotaExhausted() {
        let runtime = RootBucketFixtures.state(.failed(.quotaExhausted))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "failed-quota-exhausted"
        )
    }

    /// `.failed(other)`: generic error title.
    func test_failedOther() {
        let runtime = RootBucketFixtures.state(.failed(.timeout))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "failed-other"
        )
    }

    /// `.ready`: the neutral "no conversation selected" surface.
    func test_ready() {
        let runtime = RootBucketFixtures.state(.ready)
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "ready"
        )
    }

    // MARK: Variant samples

    func test_emptyNoHostsStandalone_dark() {
        let runtime = RootBucketFixtures.state(.empty(.noHosts))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "empty-no-hosts-standalone",
            variant: .dark
        )
    }

    func test_emptyNoHostsStandalone_ipad() {
        let runtime = RootBucketFixtures.state(.empty(.noHosts))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "empty-no-hosts-standalone",
            variant: .ipad
        )
    }

    func test_failedQuotaExhausted_largeFont() {
        let runtime = RootBucketFixtures.state(.failed(.quotaExhausted))
        assertSnapshotView(
            placeholderScreen(runtime),
            bucket: .root,
            kind: .screen,
            component: "conversation-root-placeholder",
            state: "failed-quota-exhausted",
            variant: .largeFont
        )
    }
}

// MARK: - Privacy shield and root chrome components

@MainActor
final class RootChromeSnapshots: XCTestCase {
    // MARK: Privacy shield

    func test_privacyShield() {
        assertSnapshotView(
            PrivacyShieldView(),
            bucket: .root,
            kind: .screen,
            component: "privacy-shield",
            state: "visible"
        )
    }

    func test_privacyShield_dark() {
        assertSnapshotView(
            PrivacyShieldView(),
            bucket: .root,
            kind: .screen,
            component: "privacy-shield",
            state: "visible",
            variant: .dark
        )
    }

    // MARK: Developer environment watermark

    private func watermark(_ environment: AppCloudEnvironment) -> some View {
        Color(uiColor: .systemBackground)
            .developerEnvironmentWatermark(
                EnvironmentWatermark.label(for: environment)
            )
    }

    func test_environmentWatermarkStaging() {
        assertSnapshotView(
            watermark(.staging),
            bucket: .root,
            kind: .component,
            component: "environment-watermark",
            state: "staging",
            canvas: CGSize(width: 280, height: 80)
        )
    }

    func test_environmentWatermarkLocal() {
        assertSnapshotView(
            watermark(.local),
            bucket: .root,
            kind: .component,
            component: "environment-watermark",
            state: "local",
            canvas: CGSize(width: 280, height: 80)
        )
    }

    // MARK: Fork-in-progress banner

    private func forkProgressBanner() -> some View {
        RootView(runtime: RootBucketFixtures.runtime())
            .forkProgressBanner
            .frame(maxWidth: .infinity)
    }

    func test_forkProgressBanner() {
        assertSnapshotView(
            forkProgressBanner(),
            bucket: .root,
            kind: .component,
            component: "fork-progress-banner",
            state: "in-progress",
            canvas: CGSize(width: 393, height: 88)
        )
    }
}

