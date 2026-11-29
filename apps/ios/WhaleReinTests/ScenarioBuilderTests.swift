// The scenario builder must produce the same deterministic pieces the app and
// the gallery use.

import XCTest
@testable import WhaleRein

private final class ScopedRuntimeFileManager: FileManager, @unchecked Sendable {
    let root: URL

    init(root: URL) {
        self.root = root
        super.init()
    }

    override var temporaryDirectory: URL { root.appendingPathComponent("temporary", isDirectory: true) }

    override func urls(for directory: SearchPathDirectory, in domainMask: SearchPathDomainMask) -> [URL] {
        if directory == .applicationSupportDirectory {
            return [root.appendingPathComponent("support", isDirectory: true)]
        }
        return super.urls(for: directory, in: domainMask)
    }
}

final class ScenarioBuilderTests: XCTestCase {
    @MainActor
    func testFixtureExportsAndAttachmentsStayIsolatedWhenCleanupFails() async throws {
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "conversation.baseline"))
        let source = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: .default)
        let original = try XCTUnwrap(source)
        let sentinel = original.environment.dataDirectory.appendingPathComponent("live-sentinel")
        try Data("unchanged".utf8).write(to: sentinel)
        let liveEnvironment = AppEnvironment(
            appVersion: "test", dataDirectory: original.environment.dataDirectory, scenario: .normal,
            clock: SystemClock(), uuid: { UUID() }, configuration: original.environment.configuration,
            activeInstance: original.environment.activeInstance, usesFixtures: false,
            serviceFactory: { _ in original.model.service }, preferencesFactory: { _, _ in original.model.preferences }
        )
        let previousLog = AppLog.shared
        defer {
            original.log.close()
            AppLog.install(previousLog)
            try? AppStorageLocations.removeFixtureDataDirectory(original.environment.dataDirectory)
        }
        let runtime = AppRuntime(environment: liveEnvironment, legacy: original.model, liveLog: original.log)
        let entered = await runtime.apply(scenario)
        XCTAssertTrue(entered)
        let fixtureRoot = runtime.environment.dataDirectory
        await runtime.start()
        let conversation = try XCTUnwrap(runtime.legacy.conversation)
        let attachment = AttachmentBlock(
            mediaType: "text/plain", name: "fixture.txt", size: 1,
            available: true, attachmentRef: "isolation-test"
        )
        await conversation.attachments.download(
            hostId: conversation.hostId, sessionId: conversation.sessionId, attachment: attachment
        )
        await waitUntil { conversation.attachments.state(for: attachment.attachmentRef).isVerified }
        let download = try XCTUnwrap(conversation.attachments.state(for: attachment.attachmentRef).download)
        await runtime.legacy.diagnostics.load()
        await runtime.legacy.diagnostics.confirmShare()
        let diagnostics = try XCTUnwrap(runtime.legacy.diagnostics.shareFile?.url)
        runtime.legacy.appLog.log(.info, .runtime, "fixture.isolation.test")
        let exportedLog = try runtime.legacy.appLog.store.exportSnapshot()
        let prefix = fixtureRoot.standardizedFileURL.path + "/"
        for url in [download.url, diagnostics, exportedLog] {
            XCTAssertTrue(url.standardizedFileURL.path.hasPrefix(prefix))
            XCTAssertTrue(FileManager.default.fileExists(atPath: url.path))
        }
        XCTAssertEqual(try Data(contentsOf: sentinel), Data("unchanged".utf8))

        let owner = fixtureRoot.appendingPathComponent(".owner")
        try "invalid".write(to: owner, atomically: true, encoding: .utf8)
        await runtime.exitFixture()
        XCTAssertTrue(runtime.fixtureCleanupFailed)
        XCTAssertTrue(runtime.legacy === original.model)
        XCTAssertEqual(try Data(contentsOf: sentinel), Data("unchanged".utf8))
        try String(ProcessInfo.processInfo.processIdentifier).write(to: owner, atomically: true, encoding: .utf8)
        try AppStorageLocations.removeFixtureDataDirectory(fixtureRoot)
    }

    @MainActor
    func testFixtureExitExplainsMissingSelectionButNotLoadFailure() async throws {
        for outcome in 0..<6 {
            let directory = ScenarioBuilder.temporaryDirectory()
            let preferences = PreferencesStore(directory: directory)
            preferences.update { $0.paired = true }
            let service = StubSessionService()
            let log = AppLog(store: AppLogStore(directory: directory.appendingPathComponent("logs")), appVersion: "test")
            let shell = AppShellModel(
                service: service, preferences: preferences, dataDirectory: directory,
                options: LaunchOptions(), appLog: log
            )
            let environment = AppEnvironment(
                appVersion: "test", dataDirectory: directory, scenario: .normal,
                clock: SystemClock(), uuid: { UUID() }, configuration: nil, activeInstance: nil,
                usesFixtures: false, serviceFactory: { _ in service }, preferencesFactory: { _, _ in preferences }
            )
            let previousLog = AppLog.shared
            let runtime = AppRuntime(environment: environment, legacy: shell, liveLog: log)
            await runtime.start()
            XCTAssertNotNil(shell.conversation)
            let fixture = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
            let entered = await runtime.apply(fixture)
            XCTAssertTrue(entered)
            switch outcome {
            case 0: service.hostsHandler = { [] }
            case 1: service.sessionsHandler = { _ in [] }
            case 4: service.sessionsHandler = { _ in throw SessionServiceError(.unavailable) }
            default: service.hostsHandler = { throw SessionServiceError(.unavailable) }
            }
            await runtime.exitFixture()
            await runtime.start()
            if outcome >= 3 {
                XCTAssertNil(runtime.restorationNotice)
                switch outcome {
                case 3: service.hostsHandler = { [] }
                case 4: service.sessionsHandler = { _ in [] }
                default: service.hostsHandler = nil
                }
                await runtime.legacy.retryLaunch()
                runtime.reconcileRestorationSelection(for: runtime.legacy)
            }
            switch outcome {
            case 0, 3: XCTAssertEqual(runtime.restorationNotice, .hostUnavailable)
            case 1, 4: XCTAssertEqual(runtime.restorationNotice, .sessionUnavailable)
            default: XCTAssertNil(runtime.restorationNotice)
            }
            XCTAssertEqual(runtime.showsRestorationNotice, [0, 1, 3, 4].contains(outcome))
            if outcome == 5 { XCTAssertNotNil(runtime.legacy.conversation) }
            runtime.legacy.connectivity.stopMonitoring()
            runtime.legacy.service.stopWatch()
            log.close()
            AppLog.install(previousLog)
            try? FileManager.default.removeItem(at: directory)
        }
    }

    @MainActor
    func testConfigurationRetryKeepsOldGroupUntilTheDocumentIsRepaired() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("config-retry-\(UUID().uuidString)")
        let fileManager = ScopedRuntimeFileManager(root: root)
        let dataDirectory = AppStorageLocations.applicationSupportDirectory(fileManager: fileManager)
        let document = AppStorageLocations.appConfigurationURL(in: dataDirectory)
        try fileManager.createDirectory(at: document.deletingLastPathComponent(), withIntermediateDirectories: true)
        let store = try AppConfigurationStore(documentPath: document.path)
        let instanceId = "retry-\(UUID().uuidString.lowercased())"
        try store.save(AppInstanceInput(
            id: instanceId, service: .standalone, environment: nil,
            dataDirectory: "instances/\(instanceId)/data", standaloneCAPEM: nil
        ))
        try store.activate(id: instanceId)
        let validDocument = try Data(contentsOf: document)
        try Data("invalid = [".utf8).write(to: document, options: .atomic)

        let log = AppLog(
            store: AppLogStore(directory: root.appendingPathComponent("logs")), appVersion: "test"
        )
        let result = await AppRuntime.makeGroup(
            scenario: .normal, arguments: [], fileManager: fileManager, liveLog: log
        )
        let original = try XCTUnwrap(result)
        XCTAssertNil(original.environment.configuration)
        let previousLog = AppLog.shared
        let keychain = KeychainSecretStore(service: AppStorageLocations.keychainService(instanceId: instanceId))
        defer {
            log.close()
            AppLog.install(previousLog)
            try? keychain.removeAll()
            try? fileManager.removeItem(at: root)
        }
        let runtime = AppRuntime(
            environment: original.environment, legacy: original.model, liveLog: log, fileManager: fileManager
        )
        let owner = runtime.legacy
        let generation = owner.activationGeneration
        let failed = await runtime.retryConfiguration(for: owner, generation: generation)
        XCTAssertFalse(failed)
        XCTAssertTrue(runtime.legacy === owner)

        try validDocument.write(to: document, options: .atomic)
        let recovered = await runtime.retryConfiguration(for: owner, generation: generation)
        XCTAssertTrue(recovered)
        XCTAssertEqual(runtime.legacy.activeInstance?.id, instanceId)
        XCTAssertFalse(runtime.environment.usesFixtures)
        let service = runtime.legacy.service
        do {
            _ = try await service.loadDraft(hostId: "test-host", sessionId: "test-session")
            XCTFail("An unpaired Core must not expose a draft")
        } catch {
            XCTAssertEqual((error as? SessionServiceError)?.code, .notPaired)
        }
        let marker = dataDirectory.appendingPathComponent("live-marker")
        try Data("live data".utf8).write(to: marker)
        try keychain.save(key: "fixture-isolation-marker", value: Data([1, 2, 3]))
        let persistedConfiguration = try Data(contentsOf: document)
        let keychainItems = try keychain.itemCount()
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let entered = await runtime.apply(scenario)
        XCTAssertTrue(entered)
        XCTAssertEqual(try Data(contentsOf: document), persistedConfiguration)
        XCTAssertEqual(try keychain.itemCount(), keychainItems)
        XCTAssertEqual(try Data(contentsOf: marker), Data("live data".utf8))
        await runtime.exitFixture()
        do {
            _ = try await runtime.legacy.service.loadDraft(hostId: "test-host", sessionId: "test-session")
            XCTFail("The restored Core must remain unpaired")
        } catch {
            XCTAssertEqual((error as? SessionServiceError)?.code, .notPaired)
        }
        XCTAssertEqual(try Data(contentsOf: marker), Data("live data".utf8))
        XCTAssertEqual(try keychain.itemCount(), keychainItems)
        runtime.legacy.connectivity.stopMonitoring()
        runtime.legacy.service.stopWatch()
    }

    @MainActor
    func testBootstrapToolsPreserveAPendingRootSheet() async throws {
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let result = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: .default)
        let group = try XCTUnwrap(result)
        defer {
            group.log.close()
            try? AppStorageLocations.removeFixtureDataDirectory(group.environment.dataDirectory)
        }
        let runtime = AppRuntime(environment: group.environment, legacy: group.model)
        let root = RootView(app: group.model, runtime: runtime)
        runtime.router.bootstrapToolsPresented = true
        runtime.router.present(.settings)
        XCTAssertFalse(root.canPresentRootSheet(.settings))
        root.updateRootSheet(.settings, presented: false)
        XCTAssertEqual(runtime.router.presented, .settings)
        runtime.router.bootstrapToolsPresented = false
        XCTAssertTrue(root.canPresentRootSheet(.settings))
    }

    @MainActor
    func testCancelledBootstrapDoesNotPublishARuntime() async {
        let task = Task {
            await AppRuntime.bootstrap(arguments: ["-ui-scenario", "onboarding.slow-start"])
        }
        await Task.yield()
        task.cancel()
        let runtime = await task.value
        XCTAssertNil(runtime)
    }

    @MainActor
    func testFailedFixtureBootstrapDoesNotOpenTheLiveRuntime() async throws {
        let liveDirectory = try AppStorageLocations.prepareDataDirectory()
        let sentinel = liveDirectory.appendingPathComponent("fixture-failure-\(UUID().uuidString)")
        try Data("live data".utf8).write(to: sentinel)
        defer { try? FileManager.default.removeItem(at: sentinel) }
        let logger = AppLog.shared

        let runtime = await AppRuntime.bootstrap(arguments: ["-ui-scenario", "onboarding.fixture-storage-unavailable"])
        XCTAssertNil(runtime)
        XCTAssertTrue(AppLog.shared === logger)
        XCTAssertEqual(try Data(contentsOf: sentinel), Data("live data".utf8))
    }

    func testFixtureRootRejectsASymbolicLink() throws {
        let fileManager = FileManager.default
        let root = fileManager.temporaryDirectory.appendingPathComponent("fixture-link-\(UUID().uuidString)")
        let live = root.appendingPathComponent("live")
        let link = root.appendingPathComponent("fixtures")
        defer { try? fileManager.removeItem(at: root) }
        try fileManager.createDirectory(at: live, withIntermediateDirectories: true)
        let sentinel = live.appendingPathComponent("sentinel")
        try Data("live".utf8).write(to: sentinel)
        try fileManager.createSymbolicLink(at: link, withDestinationURL: live)

        XCTAssertThrowsError(try AppStorageLocations.makeFixtureDataDirectory(baseDirectory: link))
        XCTAssertEqual(try Data(contentsOf: sentinel), Data("live".utf8))
    }

    func testFixtureCleanupKeepsFreshDirectoriesAndDoesNotFollowLinks() throws {
        let fileManager = FileManager.default
        let root = fileManager.temporaryDirectory.appendingPathComponent("fixture-cleanup-\(UUID().uuidString)")
        let fixtures = root.appendingPathComponent("fixtures")
        let old = fixtures.appendingPathComponent(UUID().uuidString)
        let fresh = fixtures.appendingPathComponent(UUID().uuidString)
        let active = fixtures.appendingPathComponent(UUID().uuidString)
        let linkedOwner = fixtures.appendingPathComponent(UUID().uuidString)
        let foreign = fixtures.appendingPathComponent("not-a-fixture")
        let outside = root.appendingPathComponent("outside")
        defer { try? fileManager.removeItem(at: root) }
        for directory in [old, fresh, active, linkedOwner, foreign, outside] {
            try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        }
        let sentinel = outside.appendingPathComponent("sentinel")
        try Data("live".utf8).write(to: sentinel)
        try fileManager.createSymbolicLink(at: fixtures.appendingPathComponent(UUID().uuidString), withDestinationURL: outside)
        try fileManager.createSymbolicLink(at: linkedOwner.appendingPathComponent(".owner"), withDestinationURL: sentinel)
        try String(Int32.max).write(to: old.appendingPathComponent(".owner"), atomically: true, encoding: .utf8)
        try String(ProcessInfo.processInfo.processIdentifier)
            .write(to: fresh.appendingPathComponent(".owner"), atomically: true, encoding: .utf8)
        try String(ProcessInfo.processInfo.processIdentifier)
            .write(to: active.appendingPathComponent(".owner"), atomically: true, encoding: .utf8)
        try fileManager.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: old.path)
        try fileManager.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: active.path)
        try fileManager.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: linkedOwner.path)
        try fileManager.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1)], ofItemAtPath: foreign.path)

        AppStorageLocations.cleanupStaleFixtureDirectories(
            fileManager: fileManager, baseDirectory: fixtures, olderThan: Date().addingTimeInterval(-60)
        )
        XCTAssertFalse(fileManager.fileExists(atPath: old.path))
        XCTAssertTrue(fileManager.fileExists(atPath: fresh.path))
        XCTAssertTrue(fileManager.fileExists(atPath: active.path))
        XCTAssertTrue(fileManager.fileExists(atPath: linkedOwner.path))
        XCTAssertTrue(fileManager.fileExists(atPath: foreign.path))
        XCTAssertEqual(try Data(contentsOf: sentinel), Data("live".utf8))
    }

    @MainActor
    func testFixtureRuntimeKeepsLiveDataAndUsesFreshRoots() async throws {
        let fileManager = FileManager.default
        let liveDirectory = try AppStorageLocations.prepareDataDirectory(fileManager: fileManager)
        let sentinel = liveDirectory.appendingPathComponent("fixture-isolation-\(UUID().uuidString)")
        let contents = Data("live data".utf8)
        try contents.write(to: sentinel)
        defer { try? fileManager.removeItem(at: sentinel) }

        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "conversation.baseline"))
        let firstGroup = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: fileManager)
        let secondGroup = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: fileManager)
        let first = try XCTUnwrap(firstGroup)
        let second = try XCTUnwrap(secondGroup)
        defer {
            try? fileManager.removeItem(at: first.environment.dataDirectory)
            try? fileManager.removeItem(at: second.environment.dataDirectory)
        }

        XCTAssertEqual(try Data(contentsOf: sentinel), contents)
        XCTAssertNotEqual(first.environment.dataDirectory, liveDirectory)
        XCTAssertNotEqual(first.environment.dataDirectory, second.environment.dataDirectory)
        XCTAssertThrowsError(try AppStorageLocations.removeFixtureDataDirectory(liveDirectory))
        XCTAssertEqual(try Data(contentsOf: sentinel), contents)
    }

    @MainActor
    func testExitingFixtureRestoresThePreviousRuntimeAndLogger() async throws {
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "conversation.baseline"))
        let source = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: .default)
        let original = try XCTUnwrap(source)
        let previousLog = AppLog.shared
        defer {
            AppLog.install(previousLog)
            try? FileManager.default.removeItem(at: original.environment.dataDirectory)
        }
        let liveEnvironment = AppEnvironment(
            appVersion: original.environment.appVersion,
            dataDirectory: original.environment.dataDirectory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: { UUID() },
            configuration: original.environment.configuration,
            activeInstance: original.environment.activeInstance,
            usesFixtures: false,
            serviceFactory: { _ in original.model.service },
            preferencesFactory: { _, _ in original.model.preferences }
        )
        AppLog.install(original.log)
        let runtime = AppRuntime(environment: liveEnvironment, legacy: original.model, liveLog: original.log)
        let originalGeneration = original.model.activationGeneration
        let oldResetCallback = original.model.settings.onDeviceReset
        original.model.isRevoked = true
        let pendingInvitation = URL(string: "whalerein://fixture-test")!
        original.model.pendingInvitationLink = pendingInvitation
        let switchStarted = expectation(description: "service switch started")
        var releaseSwitch: CheckedContinuation<Void, Never>?
        let switchTask = Task {
            await runtime.performServiceAction(for: original.model, generation: originalGeneration) {
                await withCheckedContinuation { continuation in
                    releaseSwitch = continuation
                    switchStarted.fulfill()
                }
                return nil
            }
        }
        await fulfillment(of: [switchStarted], timeout: 5)
        guard let releaseSwitch else {
            switchTask.cancel()
            XCTFail("Service switch did not start")
            return
        }
        let whileSwitching = await runtime.apply(scenario)
        XCTAssertFalse(whileSwitching)
        releaseSwitch.resume()
        let switchError = await switchTask.value
        XCTAssertNil(switchError)
        let unavailable = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.fixture-storage-unavailable"))
        let failed = await runtime.apply(unavailable)
        XCTAssertFalse(failed)
        XCTAssertTrue(runtime.legacy === original.model)
        XCTAssertTrue(AppLog.shared === original.log)
        runtime.router.showsDeveloperTools = true
        let deferredFailure = await runtime.apply(unavailable)
        XCTAssertTrue(deferredFailure)
        await runtime.completePendingScenario()
        XCTAssertTrue(runtime.scenarioTransitionFailed)
        XCTAssertTrue(runtime.legacy === original.model)
        runtime.scenarioTransitionFailed = false
        runtime.router.showsDeveloperTools = true
        let entered = await runtime.apply(scenario)
        XCTAssertTrue(entered)
        XCTAssertFalse(runtime.environment.usesFixtures)
        XCTAssertTrue(runtime.isTransitioning)
        let duplicate = await runtime.apply(unavailable)
        XCTAssertFalse(duplicate)
        XCTAssertTrue(runtime.isTransitioning)
        await runtime.completePendingScenario()
        XCTAssertTrue(runtime.environment.usesFixtures)
        XCTAssertFalse(AppLog.shared === original.log)
        let blocked = await runtime.performServiceAction(for: original.model, generation: originalGeneration) {
            XCTFail("Fixture mode must not run a live service action")
            return nil
        }
        XCTAssertEqual(blocked, .conflict)
        let firstFixtureDirectory = runtime.environment.dataDirectory
        try Data("fixture-only".utf8).write(to: firstFixtureDirectory.appendingPathComponent("fixture-data"))
        let reset = await runtime.apply(scenario)
        XCTAssertTrue(reset)
        XCTAssertFalse(FileManager.default.fileExists(atPath: firstFixtureDirectory.path))
        let secondFixtureDirectory = runtime.environment.dataDirectory
        XCTAssertNotEqual(firstFixtureDirectory, secondFixtureDirectory)
        let ownerMarker = secondFixtureDirectory.appendingPathComponent(".owner")
        try "invalid".write(to: ownerMarker, atomically: true, encoding: .utf8)
        let next = await runtime.apply(scenario)
        XCTAssertTrue(next)
        XCTAssertTrue(runtime.fixtureCleanupFailed)
        XCTAssertTrue(FileManager.default.fileExists(atPath: secondFixtureDirectory.path))
        try String(ProcessInfo.processInfo.processIdentifier).write(to: ownerMarker, atomically: true, encoding: .utf8)
        try AppStorageLocations.removeFixtureDataDirectory(secondFixtureDirectory)
        let fixtureDirectory = runtime.environment.dataDirectory

        runtime.router.showsDeveloperTools = true
        await runtime.exitFixture(openDeveloperTools: true)
        XCTAssertTrue(runtime.environment.usesFixtures)
        XCTAssertFalse(runtime.router.showsDeveloperTools)
        await runtime.completePendingFixtureExit()
        XCTAssertFalse(runtime.environment.usesFixtures)
        XCTAssertTrue(runtime.legacy === original.model)
        let stale = await runtime.performServiceAction(for: original.model, generation: originalGeneration) {
            XCTFail("A stale service action must not run after restoration")
            return nil
        }
        XCTAssertEqual(stale, .conflict)
        let staleScenario = await runtime.apply(scenario, for: original.model, generation: originalGeneration)
        XCTAssertFalse(staleScenario)
        XCTAssertTrue(AppLog.shared === original.log)
        XCTAssertTrue(runtime.legacy.isRevoked)
        XCTAssertEqual(runtime.legacy.pendingInvitationLink, pendingInvitation)
        XCTAssertTrue(runtime.router.showsDeveloperTools)
        XCTAssertFalse(FileManager.default.fileExists(atPath: fixtureDirectory.path))
        original.model.isPaired = true
        oldResetCallback()
        XCTAssertTrue(original.model.isPaired)
        original.model.settings.onDeviceReset()
        XCTAssertFalse(original.model.isPaired)
        try? FileManager.default.removeItem(at: fixtureDirectory)
    }

    @MainActor
    func testLateLiveRestoreCannotFinishWhileFixtureIsActive() async throws {
        let directory = ScenarioBuilder.temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let preferences = PreferencesStore(directory: directory)
        preferences.update { $0.paired = true }
        let service = StubSessionService()
        let hostReadStarted = expectation(description: "live host read started")
        var continuation: CheckedContinuation<[HostSummary], Error>?
        service.hostsHandler = {
            try await withCheckedThrowingContinuation { pending in
                continuation = pending
                hostReadStarted.fulfill()
            }
        }
        let log = AppLog(store: AppLogStore(directory: directory.appendingPathComponent("logs")), appVersion: "test")
        let shell = AppShellModel(
            service: service, preferences: preferences, dataDirectory: directory,
            options: LaunchOptions(), appLog: log
        )
        let environment = AppEnvironment(
            appVersion: "test", dataDirectory: directory, scenario: .normal,
            clock: SystemClock(), uuid: { UUID() }, configuration: nil, activeInstance: nil,
            usesFixtures: false, serviceFactory: { _ in service }, preferencesFactory: { _, _ in preferences }
        )
        let previousLog = AppLog.shared
        defer { AppLog.install(previousLog) }
        let runtime = AppRuntime(environment: environment, legacy: shell, liveLog: log)
        let launch = Task { await runtime.start() }
        await fulfillment(of: [hostReadStarted], timeout: 5)
        guard let pendingRead = continuation else {
            launch.cancel()
            XCTFail("Live host read did not start")
            return
        }

        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let entered = await runtime.apply(scenario)
        XCTAssertTrue(entered)
        pendingRead.resume(returning: FixtureCatalog.hosts)
        await launch.value
        XCTAssertTrue(runtime.environment.usesFixtures)
        XCTAssertNil(shell.conversation)
        XCTAssertFalse(shell.isLaunched)
        await runtime.exitFixture()
    }

    @MainActor
    func testExitRestoresTheLiveConversationAndDraft() async throws {
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "conversation.baseline"))
        let source = await AppRuntime.makeGroup(scenario: scenario, arguments: [], fileManager: .default)
        let original = try XCTUnwrap(source)
        let previousLog = AppLog.shared
        defer {
            AppLog.install(previousLog)
            try? FileManager.default.removeItem(at: original.environment.dataDirectory)
        }
        let liveEnvironment = AppEnvironment(
            appVersion: original.environment.appVersion,
            dataDirectory: original.environment.dataDirectory,
            scenario: .normal,
            clock: SystemClock(), uuid: { UUID() },
            configuration: original.environment.configuration,
            activeInstance: original.environment.activeInstance,
            usesFixtures: false,
            serviceFactory: { _ in original.model.service },
            preferencesFactory: { _, _ in original.model.preferences }
        )
        AppLog.install(original.log)
        let runtime = AppRuntime(environment: liveEnvironment, legacy: original.model, liveLog: original.log)
        await runtime.start()
        await waitUntil { runtime.legacy.conversation?.draftLease != nil }
        let initial = try XCTUnwrap(runtime.legacy.conversation)
        XCTAssertNotNil(initial.draftLease)
        initial.draft = "An unsent draft"
        initial.draftChanged()

        let fixture = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let entered = await runtime.apply(fixture)
        XCTAssertTrue(entered)
        await runtime.handleScenePhase(.background)
        XCTAssertTrue(runtime.legacy.isPrivacyShieldVisible)
        await runtime.handleScenePhase(.active)
        XCTAssertFalse(runtime.legacy.isPrivacyShieldVisible)
        await runtime.exitFixture()
        await runtime.start()
        await waitUntil { runtime.legacy.conversation?.draft == "An unsent draft" }
        let restored = try XCTUnwrap(runtime.legacy.conversation)
        XCTAssertEqual(restored.hostId, initial.hostId)
        XCTAssertEqual(restored.sessionId, initial.sessionId)
        XCTAssertEqual(restored.draft, "An unsent draft")
        restored.close()
        await restored.closeDraftFlushTask?.value
        runtime.legacy.connectivity.stopMonitoring()
    }

    @MainActor
    func testEnteringFixtureCancelsAnActiveSignIn() async throws {
        let cloudScenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "cloud.cancel-sheet"))
        let source = await AppRuntime.makeGroup(scenario: cloudScenario, arguments: [], fileManager: .default)
        let original = try XCTUnwrap(source)
        let previousLog = AppLog.shared
        defer {
            AppLog.install(previousLog)
            try? FileManager.default.removeItem(at: original.environment.dataDirectory)
        }
        let liveEnvironment = AppEnvironment(
            appVersion: original.environment.appVersion,
            dataDirectory: original.environment.dataDirectory,
            scenario: .normal,
            clock: SystemClock(), uuid: { UUID() },
            configuration: original.environment.configuration,
            activeInstance: original.environment.activeInstance,
            usesFixtures: false,
            serviceFactory: { _ in original.model.service },
            preferencesFactory: { _, _ in original.model.preferences }
        )
        AppLog.install(original.log)
        let runtime = AppRuntime(environment: liveEnvironment, legacy: original.model, liveLog: original.log)
        let cloud = try XCTUnwrap(original.model.cloudSignIn)
        await cloud.signIn()
        XCTAssertEqual(cloud.phase, .authorizing)

        let fixture = try XCTUnwrap(ScenarioCatalog.scenario(id: "onboarding.unpaired"))
        let entered = await runtime.apply(fixture)
        XCTAssertTrue(entered)
        XCTAssertEqual(cloud.phase, .signedOut)
        XCTAssertTrue(cloud.wasCancelled)
        await runtime.exitFixture()
    }

    @MainActor
    func testBuildsLaunchValuesFromTheScenario() throws {
        let scenario = try XCTUnwrap(ScenarioCatalog.scenario(id: "conversation.streaming"))
        let options = ScenarioBuilder.launchOptions(for: scenario)
        XCTAssertEqual(options.serviceMode, .fixtures)
        XCTAssertTrue(options.resetState)
        XCTAssertTrue(options.streamOnOpen)
        XCTAssertTrue(options.seedPairedFixture)
    }

    @MainActor
    func testServiceMatchesTheScenarioInstanceAndDraftStore() {
        let scenario = ScenarioCatalog.scenario(id: "cloud.signed-in")!
        let directory = ScenarioBuilder.temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let service = ScenarioBuilder.service(for: scenario, directory: directory)
        XCTAssertEqual(service.instanceId, "cloud-production")
        XCTAssertEqual(service.serviceKind, .cloud)
    }

    @MainActor
    func testConversationModelUsesTheScenarioService() {
        let scenario = ScenarioCatalog.scenario(id: "conversation.baseline")!
        let directory = ScenarioBuilder.temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = ScenarioBuilder.conversationModel(for: scenario, directory: directory)
        XCTAssertEqual(model.hostId, "studio-mac")
        XCTAssertEqual(model.sessionId, "s-001")
    }
}
