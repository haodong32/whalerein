// Real-filesystem activation tests for `AppRuntime.switchInstance`.
//
// The first Cloud -> Standalone switch on a fresh install used to fail because
// `MobileAppController.open` cannot read an instance config that was never
// materialized. These tests run against the real configuration document and the
// real live bridge (no fixture bridge factory) so the activation order and the
// rollback guarantee are measured, not emulated.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Instance switch activation")
@MainActor
struct InstanceSwitchTests {
    private func makeDirectory(_ label: String) throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleRein\(label)-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    private func standaloneInstance(_ runtime: AppRuntime) throws -> AppInstance {
        let config = try #require(runtime.environment.configuration)
        return try #require(config.instances.first(where: { $0.isStandalone }))
    }

    @Test("the first Cloud to Standalone switch materializes the target and persists it")
    func firstSwitchMaterializesAndPersists() async throws {
        let directory = try makeDirectory("FirstSwitch")
        defer { try? FileManager.default.removeItem(at: directory) }

        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: directory))
        let standalone = try standaloneInstance(runtime)
        let previousBridge = try #require(runtime.bridge)

        #expect(runtime.activeInstance?.id == "cloud-production")
        // Bootstrap materializes every instance; delete the target again so the
        // switch has to prepare it before `MobileAppController.open` can read it.
        try FileManager.default.removeItem(at: standalone.configPath)
        #expect(!FileManager.default.fileExists(atPath: standalone.configPath.path))

        #expect(await runtime.switchInstance(id: "standalone") == nil)

        #expect(runtime.activeInstance?.id == "standalone")
        #expect(runtime.bridge !== previousBridge)
        #expect(FileManager.default.fileExists(atPath: standalone.configPath.path))

        // A fresh store over the same document reads the committed selection,
        // which is what survives an app restart.
        let documentPath = try #require(runtime.environment.configuration?.documentPath)
        let reopened = try AppConfigurationStore(documentPath: documentPath)
        #expect(reopened.activeInstance.id == "standalone")
    }

    @Test("a failed target bridge leaves the persisted Cloud selection untouched")
    func failedSwitchDoesNotPolluteActiveInstance() async throws {
        let directory = try makeDirectory("FailedSwitch")
        defer { try? FileManager.default.removeItem(at: directory) }

        let config = try AppComposition.makeConfigurationStore(dataDirectory: directory)
        let cloudBridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let environment = AppEnvironment(
            appVersion: "0.1.0-test",
            dataDirectory: directory,
            scenario: .normal,
            clock: SystemClock(),
            uuid: UUID.init,
            configuration: config,
            activeInstance: config.activeInstance,
            usesFixtures: false,
            bridgeFactory: { instance in
                if instance.isStandalone { throw BootstrapError.bridgeUnavailable(.unavailable) }
                return try AppStateBridge.scenario("sessions.multi-workspace")
            }
        )
        let runtime = AppRuntime(environment: environment, bridge: cloudBridge)
        let standalone = try standaloneInstance(runtime)

        #expect(await runtime.switchInstance(id: "standalone") == .bridgeUnavailable(.unavailable))

        // The target config was materialized (prepare ran), but nothing was
        // persisted and the running activation did not change.
        #expect(FileManager.default.fileExists(atPath: standalone.configPath.path))
        #expect(runtime.activeInstance?.id == "cloud-production")
        #expect(runtime.bridge === cloudBridge)
        let reopened = try AppConfigurationStore(documentPath: config.documentPath)
        #expect(reopened.activeInstance.id == "cloud-production")
    }

    @Test("repeated switches keep the document consistent across restarts")
    func repeatedSwitchRoundTrips() async throws {
        let directory = try makeDirectory("RepeatSwitch")
        defer { try? FileManager.default.removeItem(at: directory) }

        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: directory))
        let documentPath = try #require(runtime.environment.configuration?.documentPath)

        for id in ["standalone", "cloud-production", "standalone"] {
            #expect(await runtime.switchInstance(id: id) == nil, "switch to \(id)")
            #expect(runtime.activeInstance?.id == id)
            let reopened = try AppConfigurationStore(documentPath: documentPath)
            #expect(reopened.activeInstance.id == id)
        }

        let instances = try AppConfigurationStore(documentPath: documentPath).instances
        #expect(Set(instances.map(\.id)) == ["cloud-production", "standalone"])
    }

    @Test("an instance switch rebuilds Settings against the app-owned data directory")
    func switchRebuildsSettingsWithAppDataDirectory() async throws {
        let directory = try makeDirectory("SettingsDataPath")
        defer { try? FileManager.default.removeItem(at: directory) }

        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: directory))
        let previousSettings = runtime.settings
        #expect(runtime.settings.dataPath == runtime.environment.dataDirectory.path)

        #expect(await runtime.switchInstance(id: "standalone") == nil)

        let standalone = try standaloneInstance(runtime)
        #expect(runtime.settings !== previousSettings)
        #expect(
            runtime.settings.dataPath == runtime.environment.dataDirectory.path,
            "the rebuilt Settings model must render the app-owned root, never the target instance's Core data_dir"
        )
        // The bridge's shell-owned directory is the target instance's
        // `shellDirectory`; it is what attachment staging uses.
        #expect(runtime.bridge?.shellInstanceDirectory == standalone.shellDirectory)
    }

    @Test("first switchToService to createLocal and createStaging succeeds cleanly")
    func switchToServiceCreatesLocalAndStaging() async throws {
        let directory = try makeDirectory("CreateLocalStaging")
        defer { try? FileManager.default.removeItem(at: directory) }

        let runtime = try #require(await AppRuntime.bootstrap(arguments: [], dataDirectory: directory))
        let localOption = try #require(
            runtime.serviceSelectionContext.options.first(where: { $0.kind == .createLocal })
        )
        #expect(await runtime.switchToService(localOption) == nil)
        #expect(runtime.activeInstance?.id == "cloud-local")

        let stagingOption = try #require(
            runtime.serviceSelectionContext.options.first(where: { $0.kind == .createStaging })
        )
        #expect(await runtime.switchToService(stagingOption) == nil)
        #expect(runtime.activeInstance?.id == "cloud-staging")
    }
}
