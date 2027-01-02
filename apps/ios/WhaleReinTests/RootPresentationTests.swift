// Root presentation lifecycle: identity-loss sheet dismissal, the
// upgrade-required recovery entry, and the detail-placeholder projection after
// a Host switch. These are deterministic runtime seams; the SwiftUI sheets
// themselves are not exercised here.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Root presentation lifecycle")
@MainActor
struct RootPresentationTests {
    /// Locate one app source file from this test file's path so wiring
    /// assertions do not depend on the test working directory.
    private static func appSource(_ relativePath: String) throws -> String {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return try String(
                    contentsOf: candidate.appendingPathComponent(relativePath),
                    encoding: .utf8
                )
            }
            directory.deleteLastPathComponent()
        }
        Issue.record("app source root not found from #filePath")
        return ""
    }

    // MARK: - Owned sheets

    private func seededRuntime() throws -> (AppRuntime, URL) {
        let (runtime, directory) = try makePatrolRuntime()
        runtime.presentation.management = .details(hostId: "host-a", sessionId: "session-a")
        runtime.presentation.createHostId = "host-a"
        runtime.presentation.showsCreate = true
        runtime.presentation.forkingSessionId = "host-a/session-a"
        runtime.presentation.forkFailure = ForkFailure(
            hostId: "host-a",
            sessionId: "session-a",
            message: "fork failed"
        )
        runtime.presentation.showsStandalonePairing = true
        runtime.presentation.standalonePairingIsRoot = true
        return (runtime, directory)
    }

    private func expectNoOwnedSheets(_ runtime: AppRuntime) {
        // The details/create sheets carry identity-scoped session data, so none
        // of the owned presentation may survive the identity that opened it.
        #expect(runtime.presentation.management == nil)
        #expect(!runtime.presentation.showsCreate)
        #expect(runtime.presentation.createHostId == nil)
        #expect(runtime.presentation.forkingSessionId == nil)
        #expect(runtime.presentation.forkFailure == nil)
        #expect(!runtime.presentation.showsStandalonePairing)
        #expect(!runtime.presentation.standalonePairingIsRoot)
    }

    @Test("revocation dismisses sheets owned by the previous identity")
    func revocationDismissesOwnedSheets() throws {
        let (runtime, directory) = try seededRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.enterRevoked()

        expectNoOwnedSheets(runtime)
    }

    @Test("cloud sign-out dismisses sheets owned by the previous identity")
    func signOutDismissesOwnedSheets() throws {
        let (runtime, directory) = try seededRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.cloudDidSignOut()

        expectNoOwnedSheets(runtime)
    }

    @Test("device reset dismisses sheets owned by the previous identity")
    func deviceResetDismissesOwnedSheets() throws {
        let (runtime, directory) = try seededRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.deviceDidReset()

        expectNoOwnedSheets(runtime)
    }

    @Test("activation replacement dismisses root-owned presentation")
    func activationReplacementDismissesOwnedSheets() async throws {
        let (runtime, directory) = try seededRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        #expect(await runtime.switchInstance(id: "cloud-production") == nil)

        expectNoOwnedSheets(runtime)
    }

    // MARK: - Keychain-locked cold launch

    @Test("a keychain-blocked launch selects the locked-device root")
    func keychainBlockedLaunchSelectsLockedRoot() throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }

        runtime.bridge = nil
        runtime.isPaired = false
        runtime.cloudSignIn = nil
        runtime.bootstrapError = .keychainUnavailable
        runtime.didFinishLaunchRestore = true
        runtime.rootState = .restoring

        #expect(runtime.rootContent == .keychainLocked)

        runtime.bootstrapError = .configuration
        #expect(runtime.rootContent == .unavailable(.configuration))
    }

    // MARK: - Upgrade-required recovery

    // MARK: - Core landing projection

    private func landingRoot(
        landing: ShellLandingState?,
        isRevoked: Bool = false,
        isUpgradeRequired: Bool = false,
        bootstrapError: BootstrapError? = nil,
        hasBridge: Bool = true,
        keychainUnavailable: Bool = false,
        didFinishLaunchRestore: Bool = true,
        isPaired: Bool = false,
        hasCloudSignIn: Bool = true,
        prefersInvitation: Bool = false
    ) -> RootContent {
        AppRuntime.rootContent(
            landing: landing,
            isRevoked: isRevoked,
            isUpgradeRequired: isUpgradeRequired,
            bootstrapError: bootstrapError,
            hasBridge: hasBridge,
            keychainUnavailable: keychainUnavailable,
            didFinishLaunchRestore: didFinishLaunchRestore,
            isPaired: isPaired,
            hasCloudSignIn: hasCloudSignIn,
            prefersInvitationAfterDeviceReset: prefersInvitation
        )
    }

    @Test("Core's landing decides the root surface")
    func rootContentFollowsCoreLanding() {
        #expect(
            landingRoot(
                landing: .paired(activeHostId: "host-a", landingSession: nil),
                isPaired: true
            ) == .paired
        )
        #expect(landingRoot(landing: .signedIn) == .cloudSignIn)
        #expect(landingRoot(landing: .unpaired) == .cloudSignIn)
        #expect(landingRoot(landing: .revoked) == .revoked)
        #expect(
            landingRoot(
                landing: .upgradeRequired(
                    error: AppError(code: .protocolIncompatible, retryable: false)
                )
            ) == .upgradeRequired
        )
        #expect(
            landingRoot(landing: .unpaired, hasCloudSignIn: false) == .standalonePairing
        )
        #expect(
            landingRoot(landing: .unpaired, hasBridge: false, hasCloudSignIn: false)
                == .unavailable(.configuration)
        )
    }

    @Test("shell-owned overrides keep their precedence over Core's landing")
    func rootContentKeepsShellOverrides() {
        // Revocation is terminal even if a stale landing still says paired.
        #expect(
            landingRoot(
                landing: .paired(activeHostId: "host-a", landingSession: nil),
                isRevoked: true
            ) == .revoked
        )
        #expect(
            landingRoot(landing: .signedIn, isUpgradeRequired: true) == .upgradeRequired
        )
        // A pre-bridge Keychain failure wins over an absent landing.
        #expect(
            landingRoot(
                landing: nil,
                bootstrapError: .keychainUnavailable,
                hasBridge: false,
                keychainUnavailable: true
            ) == .keychainLocked
        )
        // The UI restore gate owns the spinner.
        #expect(
            landingRoot(
                landing: .paired(activeHostId: "host-a", landingSession: nil),
                didFinishLaunchRestore: false,
                isPaired: true
            ) == .restoring
        )
        // An invitation-first reset routes an unpaired Standalone shell to its
        // pairing container even while a Cloud model exists.
        #expect(
            landingRoot(landing: .unpaired, prefersInvitation: true) == .standalonePairing
        )
    }

    @Test("Policy A opens only Core's landing session for the shown Host")
    func landingConversationFollowsCore() {
        let lastSession = LastSessionRef(hostId: "host-a", sessionId: "session-a", title: "Session A")
        #expect(
            AppRuntime.landingConversation(
                landing: .paired(
                    activeHostId: "host-a",
                    landingSession: SessionRef(hostId: "host-a", sessionId: "session-a")
                ),
                hostId: "host-a",
                lastSession: lastSession
            )?.sessionId == "session-a"
        )
        #expect(
            AppRuntime.landingConversation(
                landing: .paired(
                    activeHostId: "host-a",
                    landingSession: SessionRef(hostId: "host-a", sessionId: "session-a")
                ),
                hostId: "host-a",
                lastSession: lastSession
            )?.title == "Session A"
        )
        // No landing session (idle last session) means the workbench.
        #expect(
            AppRuntime.landingConversation(
                landing: .paired(activeHostId: "host-a", landingSession: nil),
                hostId: "host-a",
                lastSession: lastSession
            ) == nil
        )
        // The landing session belongs to another Host than the one shown.
        #expect(
            AppRuntime.landingConversation(
                landing: .paired(
                    activeHostId: "host-b",
                    landingSession: SessionRef(hostId: "host-b", sessionId: "session-b")
                ),
                hostId: "host-a",
                lastSession: lastSession
            ) == nil
        )
        // An unpaired landing never opens a conversation.
        #expect(
            AppRuntime.landingConversation(
                landing: .unpaired,
                hostId: "host-a",
                lastSession: lastSession
            ) == nil
        )
    }

    @Test("the upgrade placeholder retry re-attempts the Host/session load")
    func upgradeRetryReattemptsLoad() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()

        // Mid-session incompatibility: bootstrap already finished and a
        // conversation may be open, so the plain `bootstrapConversation` gate
        // would make the placeholder's only action a no-op.
        runtime.rootState = .upgradeRequired(.protocolIncompatible)
        runtime.didBootstrap = true
        var loads: [String] = []
        runtime.sessionLoadProbe = { hostId in loads.append(hostId) }

        // The placeholder's action, not `retryLaunch` directly: the runtime test
        // must exercise the same entry the view button uses.
        await runtime.retryBlockedRoot()

        let hostId = try #require(runtime.selectedHostId)
        #expect(
            loads == [hostId],
            "the upgrade retry must re-attempt exactly the selected Host's session load"
        )
        #expect(
            runtime.rootState != .upgradeRequired(.protocolIncompatible),
            "a successful retry must leave the stuck upgrade root"
        )
        #expect(runtime.didBootstrap)
        // Observable end state, independent of the DEBUG probe: the recovery
        // reloaded Core's list for that Host and the root is usable again.
        #expect(runtime.bridge?.sessionHostId == hostId)
        #expect(!(runtime.bridge?.sessionRows.isEmpty ?? true))
        #expect(runtime.rootState == .ready)
    }

    @Test("exiting a launch-opened session keeps it closed across subsequent bootstrap calls")
    func exitingLaunchOpenedSessionDoesNotReopen() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()

        #expect(runtime.conversation != nil)
        #expect(runtime.didBootstrap)

        runtime.closeConversation()
        #expect(runtime.conversation == nil)

        await runtime.bootstrapConversation()
        #expect(
            runtime.conversation == nil,
            "closing a launch-opened session must not re-open it on a subsequent bootstrap"
        )

        let launchSource = try Self.appSource("App/ShellLaunchCoordinator.swift")
        let landingStart = try #require(launchSource.range(of: "private func finishPairedLanding("))
        let openCall = try #require(
            launchSource.range(
                of: "runtime.openConversation(",
                range: landingStart.lowerBound..<launchSource.endIndex
            )
        )
        let landingBlock = launchSource[landingStart.lowerBound..<openCall.upperBound]
        #expect(
            landingBlock.contains("runtime.didBootstrap = true"),
            "Policy A launch landing must mark didBootstrap before opening the session"
        )

        let listSource = try Self.appSource("Views/SessionListView.swift")
        let prepareStart = try #require(listSource.range(of: "private func prepare() async"))
        let prepareEnd = listSource.range(
            of: "\n    }",
            range: prepareStart.upperBound..<listSource.endIndex
        )?.upperBound ?? listSource.endIndex
        let prepareBlock = listSource[prepareStart.lowerBound..<prepareEnd]
        #expect(
            !prepareBlock.contains("selectedId ="),
            "SessionListView.prepare() must not write selectedId asynchronously"
        )
    }

    @Test("the upgrade placeholder retry routes to the runtime recovery entry")
    func upgradePlaceholderRetryIsWired() throws {
        let source = try Self.appSource("Views/RootChromeViews.swift")
        let upgrade = try #require(source.range(of: "case .upgradeRequired(let code)"))
        let retryID = try #require(
            source.range(
                of: "conversation.upgradeRetry",
                range: upgrade.lowerBound..<source.endIndex
            )
        )
        let block = source[upgrade.lowerBound..<retryID.upperBound]
        #expect(
            block.contains("retryBlockedRoot()"),
            "the upgrade placeholder must call the shared runtime recovery entry"
        )
        #expect(
            !block.contains("bootstrapConversation()"),
            "the upgrade retry must not call the gated bootstrap directly"
        )
    }

    // MARK: - Detail placeholder projection

    @Test("a completed Host switch re-projects the detail placeholder")
    func hostSwitchReprojectsPlaceholder() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let hostId = try #require(runtime.bridge?.hosts.first?.hostId)
        runtime.closeConversation()
        // The previous Host had no sessions; the Host we switch to does.
        runtime.rootState = .empty(.noSessions)

        await runtime.selectHostInSwitcher(hostId)

        #expect(!(runtime.bridge?.sessionRows.isEmpty ?? true))
        #expect(
            runtime.rootState == .ready,
            "the detail column must agree with the Host the sidebar now lists"
        )
    }

    @Test("only a conversation-free, non-blocking root is re-projected")
    func placeholderProjectionRules() {
        // Sidebar and detail agree after the switch.
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .empty(.noSessions),
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .ready
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .ready,
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: false
            ) == .empty(.noSessions)
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .empty(.noSessions),
                conversationOpen: false,
                hostsEmpty: true,
                hostHasSessions: false
            ) == .empty(.noHosts)
        )
        // A stale failure placeholder yields to a successful load.
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .failed(.hostOffline),
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .ready
        )
        // An open conversation owns the detail column.
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .empty(.noSessions),
                conversationOpen: true,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .empty(.noSessions)
        )
        // Blocking and in-flight states keep their own meaning.
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .ready,
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: false,
                isSessionListLoading: true
            ) == .ready
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .empty(.noSessions),
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: false,
                isSessionListLoading: true
            ) == .ready
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .ready,
                conversationOpen: false,
                hostsEmpty: true,
                hostHasSessions: false,
                isSessionListLoading: true
            ) == .empty(.noHosts)
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .revoked,
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .revoked
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .upgradeRequired(.protocolIncompatible),
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .upgradeRequired(.protocolIncompatible)
        )
        #expect(
            AppRuntime.rootStateAfterHostSwitch(
                current: .restoring,
                conversationOpen: false,
                hostsEmpty: false,
                hostHasSessions: true
            ) == .restoring
        )
    }

    @Test("BUG-63: cold start keeps root ready and preserves pendingDeepLink while session list is loading")
    func coldStartLoadingSessionListStaysReadyAndPreservesDeepLink() async throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinBug63-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let config = AppComposition.makeFixtureConfigurationStore(dataDirectory: dir)
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        bridge.shellInstanceDirectory = dir
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)

        let env = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: dir,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: config.activeInstance,
            usesFixtures: false,
            bridgeFactory: { _ in try AppStateBridge.scenario("sessions.multi-workspace") },
            backgroundExecution: FakeBackgroundExecutionProvider()
        )
        let runtime = AppRuntime(environment: env, bridge: bridge)

        let expectedDeepLink = AppRuntime.DeepLinkTarget.openSession(
            hostId: hostId,
            sessionId: "pending-session",
            focus: nil
        )
        runtime.pendingDeepLink = expectedDeepLink
        bridge.hostsLoadStatus = .loading

        bridge.dispatchInterceptor = { action, _ in
            guard case .bootstrap = action else { return false }
            if var shell = bridge.shell {
                shell.revision += 1
                shell.loading = true
                shell.landing = .paired(activeHostId: hostId, landingSession: nil)
                bridge.apply(.shell(shell))
            }
            if var list = bridge.sessionList {
                list.revision += 1
                list.hostId = hostId
                list.displayState = .loading
                list.rows = []
                bridge.apply(.sessionList(list))
            }
            return true
        }
        defer { bridge.dispatchInterceptor = nil }

        await runtime.launchRestore()

        #expect(
            runtime.rootState == .ready,
            "a loading session list during Bootstrap Phase 2 must not flash .empty(.noSessions)"
        )
        #expect(
            runtime.pendingDeepLink == expectedDeepLink,
            "pendingDeepLink must be preserved while sessions are still loading"
        )
    }

    @Test("BUG-63: selectHostInSwitcher keeps root ready while the new Host session list is loading")
    func hostSwitchLoadingSessionListStaysReady() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        await runtime.launchRestore()
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.hosts.first?.hostId)
        runtime.closeConversation()
        runtime.rootState = .ready

        bridge.dispatchInterceptor = { action, _ in
            guard case .loadSessions = action else { return false }
            if var list = bridge.sessionList {
                list.revision += 1
                list.hostId = hostId
                list.displayState = .loading
                list.rows = []
                bridge.apply(.sessionList(list))
            }
            return true
        }
        defer { bridge.dispatchInterceptor = nil }

        await runtime.selectHostInSwitcher(hostId)

        #expect(
            runtime.rootState == .ready,
            "switching to a Host whose session list is still .loading must not project .empty(.noSessions)"
        )
    }

    // MARK: - Next review

    @Test("the next-review capsule switches session and queues any-pending focus")
    func nextReviewCapsuleOpensAttentionSession() async throws {
        let (runtime, directory) = try makePatrolRuntime()
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try #require(runtime.bridge)
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let row = try #require(
            bridge.sessionRows.first { $0.sessionId != bridge.openSessionId }
        )
        let target = AttentionSessionTarget(
            session: SessionRef(hostId: hostId, sessionId: row.sessionId),
            title: row.title
        )

        RootFlowPresentation(app: runtime).openAttentionSession(target)

        #expect(runtime.conversation?.hostId == hostId)
        #expect(runtime.conversation?.sessionId == row.sessionId)
        #expect(runtime.conversation?.title == row.title)
        #expect(bridge.pendingSessionFocus?.hostId == hostId)
        #expect(bridge.pendingSessionFocus?.sessionId == row.sessionId)
        #expect(bridge.pendingSessionFocus?.target == .anyPending)
        #expect((bridge.pendingSessionFocus?.nonce ?? 0) > 0)
    }
}
