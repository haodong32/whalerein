// Tests for session management (grouped model catalog, details, create, fork)
// through AppStateBridge.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Session management bridge")
@MainActor
struct SessionManagementTests {
    private func scopedBridge() async throws -> (AppStateBridge, String, String) {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let sessionId = try #require(bridge.sessionRows.first?.sessionId)
        return (bridge, hostId, sessionId)
    }

    @Test("ready scenario loads session details and the grouped model picker")
    func loadsCatalogAndDetails() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()

        await bridge.loadSessionDetails(hostId: hostId, sessionId: sessionId)
        let inspection = try #require(bridge.inspection(for: hostId, sessionId: sessionId))
        #expect(inspection.detailsStatus == .ready)
        #expect(inspection.details?.sessionId == sessionId)

        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
        let loaded = try #require(bridge.inspection(for: hostId, sessionId: sessionId))
        #expect(loaded.catalogStatus == .ready)
        #expect(loaded.catalog != nil)

        let picker = try #require(loaded.picker)
        #expect(picker.groups.count == 1)
        #expect(picker.groups.first?.name == "OpenAI")
        #expect(picker.groups.first?.models.count == 2)
        #expect(picker.groups.first?.models.first(where: { $0.isEffective })?.model == "gpt-5")
        #expect(picker.groups.first?.isEffective == true)
        #expect(picker.effective?.providerName == "OpenAI")
    }

    @Test("a failed provider expands grouped rows with a localized failure name")
    func failedProviderIsSurfaced() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)

        let picker = try #require(
            bridge.sessionManagement?.picker
                ?? bridge.inspection(for: hostId, sessionId: sessionId)?.picker
        )
        #expect(picker.showGroups, "one failed provider must switch the picker to grouped rows")
        #expect(picker.failures.count == 1)
        #expect(picker.failures.first?.name == "Anthropic")
        #expect(picker.failures.first?.code == "unsupported_capability")
    }

    @Test("create support probe populates agents for the host")
    func loadsCreateSupport() async throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = try #require(bridge.shell?.hosts.first?.hostId)
        await bridge.loadCreateSupport(hostId: hostId)
        #expect(bridge.sessionManagement != nil)
        #expect(!(bridge.sessionManagement?.agents.isEmpty ?? true))
    }

    @Test("fork reads the Core-inserted child row from the session list")
    func forkReadsInsertedChildRow() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()

        await bridge.forkSession(hostId: hostId, sessionId: sessionId)

        let fork = try #require(bridge.sessionManagement?.fork)
        #expect(fork.status == .confirmed)
        #expect(fork.childSessionId == "\(sessionId)-fork")
        let child = bridge.sessionRows.first { $0.sessionId == "\(sessionId)-fork" }
        #expect(child != nil, "Core must insert the forked child into the session list")
        #expect(child?.hostId == hostId)
    }

    @Test("ComposerOptions projects a preloaded cached picker when the Host is offline")
    func composerOptionsProjectsPreloadedCachedPickerWhenHostOffline() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)

        var management = try #require(bridge.sessionManagement)
        let cachedPicker = try #require(management.picker)
        #expect(management.catalogStatus == .ready)
        #expect(cachedPicker.groups.flatMap(\.models).map(\.model) == ["gpt-5", "gpt-5-mini"])

        // View-projection test only. Swift cannot drive the real encrypted Core
        // cache offline without a live Host or a new Core fixture hook, so this
        // applies the cached/offline SessionManagement projection Core publishes
        // after its resolver hydrates the persisted mapping and catalog: the
        // picker is Ready while the passive session-model read failed with
        // hostOffline. Core's own cached-list/deep-link tests prove hydration;
        // this proves ComposerOptions keeps rendering the cached picker instead
        // of replacing it with a loading or error placeholder. A bridge-level
        // load-failure retention test is not injectable through AppStateBridge
        // today (loadSessionModel has no failure seam); see the task report.
        management.revision += 1
        management.catalogError = nil
        management.picker = cachedPicker
        management.sessionModelStatus = .failed
        management.sessionModelError = AppError(code: .hostOffline, retryable: true)
        bridge.apply(.sessionManagement(management))

        let options = ComposerOptionsView(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            source: .active
        )
        let picker = try #require(options.picker)
        #expect(options.isModelLoading == false)
        #expect(options.management?.catalogStatus == .ready)
        #expect(options.management?.catalogError == nil)
        #expect(picker == cachedPicker)
        #expect(picker.stale == false)
        #expect(picker.groups.flatMap(\.models).map(\.model) == ["gpt-5", "gpt-5-mini"])
        #expect(picker.effective?.provider == "openai")
        #expect(picker.effective?.model == "gpt-5")
    }

    @Test("BUG-65: ComposerOptions treats empty picker while catalog is loading as loading")
    func composerOptionsEmptyPickerWhileCatalogLoadingIsLoading() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        var management = try #require(bridge.sessionManagement)
        management.revision += 1
        management.picker = ModelPickerView(
            groups: [],
            effective: nil,
            failures: [],
            showGroups: false,
            stale: false,
            defaultNote: nil
        )
        management.effectiveModel = nil
        management.catalogStatus = .loading
        management.catalogError = nil
        management.sessionModelStatus = .ready
        bridge.apply(.sessionManagement(management))

        let options = ComposerOptionsView(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            source: .active
        )
        #expect(
            options.isModelLoading == true,
            "empty picker with catalogStatus == .loading must render loading rather than unavailable"
        )

        // Boundary: sessionModelStatus == .loading with empty picker is also loading.
        management.revision += 1
        management.catalogStatus = .ready
        management.sessionModelStatus = .loading
        bridge.apply(.sessionManagement(management))
        #expect(options.isModelLoading == true)

        // Boundary: settled empty picker (both .ready) is no longer loading -> unavailable.
        management.revision += 1
        management.catalogStatus = .ready
        management.sessionModelStatus = .ready
        bridge.apply(.sessionManagement(management))
        #expect(options.isModelLoading == false)

        // Boundary: picker with provider failures while loading keeps showing failures.
        management.revision += 1
        management.catalogStatus = .loading
        management.picker = ModelPickerView(
            groups: [],
            effective: nil,
            failures: [AppModelProviderFailureView(id: "openai", name: "OpenAI", code: "timeout")],
            showGroups: false,
            stale: false,
            defaultNote: nil
        )
        bridge.apply(.sessionManagement(management))
        #expect(options.isModelLoading == false)
    }

    @Test("ComposerOptionsBar distinguishes loading, failed, unselected, known, and offline states")
    func composerOptionsBarBadgeStates() async throws {
        let bridge = try AppStateBridge.scenario("management.model-picker")
        let hostId = bridge.openHostId
        let sessionId = bridge.openSessionId
        let bar = ComposerOptionsBar(
            bridge: bridge,
            hostId: hostId,
            sessionId: sessionId,
            open: {}
        )

        // When a model is known, show its name both online and offline.
        #expect(bridge.sessionManagement?.modelBadgeState == .known)
        #expect(bar.titleText(canSelect: true) == "GPT-5")
        #expect(bar.titleText(canSelect: false) == "GPT-5")

        // When no matching management snapshot exists yet, an online bar shows loading.
        let unmatchedBar = ComposerOptionsBar(
            bridge: bridge,
            hostId: hostId,
            sessionId: "unmatched-session",
            open: {}
        )
        #expect(unmatchedBar.isBusy(canSelect: true) == true)
        #expect(unmatchedBar.titleText(canSelect: true) == L10nKey.modelLoading.string)
        #expect(unmatchedBar.isBusy(canSelect: false) == false)
        #expect(unmatchedBar.titleText(canSelect: false) == L10nKey.modelOffline.string)

        var management = try #require(bridge.sessionManagement)
        management.revision += 1
        management.picker = nil
        management.effectiveModel = nil
        management.sessionModelStatus = .idle
        management.modelBadgeState = .loading
        bridge.apply(.sessionManagement(management))

        #expect(bar.isBusy(canSelect: true) == true)
        #expect(bar.hasWarning(canSelect: true) == false)
        #expect(bar.titleText(canSelect: true) == L10nKey.modelLoading.string)
        #expect(bar.isBusy(canSelect: false) == false)
        #expect(bar.titleText(canSelect: false) == L10nKey.modelOffline.string)

        management.revision += 1
        management.sessionModelStatus = .failed
        management.modelBadgeState = .failed
        bridge.apply(.sessionManagement(management))

        #expect(bar.isBusy(canSelect: true) == false)
        #expect(bar.hasWarning(canSelect: true) == true)
        #expect(bar.titleText(canSelect: true) == L10nKey.modelLoadFailed.string)
        #expect(bar.hasWarning(canSelect: false) == false)
        #expect(bar.titleText(canSelect: false) == L10nKey.modelOffline.string)

        management.revision += 1
        management.sessionModelStatus = .ready
        management.modelBadgeState = .unselected
        bridge.apply(.sessionManagement(management))

        #expect(bar.isBusy(canSelect: true) == false)
        #expect(bar.hasWarning(canSelect: true) == false)
        #expect(bar.titleText(canSelect: true) == L10nKey.modelChoose.string)
    }

    @Test("SessionDetailsView model summary follows Core modelBadgeState")
    func sessionDetailsModelSummaryFollowsBadgeState() async throws {
        let (bridge, hostId, sessionId) = try await scopedBridge()
        await bridge.loadSessionDetails(hostId: hostId, sessionId: sessionId)
        let details = SessionDetailsView(
            hostId: hostId,
            sessionId: sessionId,
            bridge: bridge
        )

        var management = try #require(bridge.sessionManagement)
        var inspection = try #require(management.inspection)
        management.revision += 1
        inspection.picker = nil
        inspection.effectiveModel = nil
        inspection.sessionModelStatus = .idle
        inspection.modelBadgeState = .loading
        management.inspection = inspection
        bridge.apply(.sessionManagement(management))
        #expect(details.modelSummary == L10nKey.modelLoading.string)

        management.revision += 1
        inspection.sessionModelStatus = .failed
        inspection.sessionModelError = AppError(code: .timeout, retryable: true)
        inspection.modelBadgeState = .failed
        management.inspection = inspection
        bridge.apply(.sessionManagement(management))
        #expect(details.modelSummary == L10nKey.modelLoadFailed.string)

        management.revision += 1
        inspection.sessionModelError = AppError(code: .unsupported, retryable: false)
        management.inspection = inspection
        bridge.apply(.sessionManagement(management))
        #expect(details.modelSummary == L10nKey.modelUnavailable.string)

        management.revision += 1
        inspection.sessionModelStatus = .ready
        inspection.sessionModelError = nil
        inspection.modelBadgeState = .unselected
        management.inspection = inspection
        bridge.apply(.sessionManagement(management))
        #expect(details.modelSummary == L10nKey.modelChoose.string)
    }
}
