// Settings model: the on-demand log-export phase machine and the destructive
// action guards. Every test roots its model in a unique temp directory with an
// isolated AppLog, so nothing touches the real Library, Keychain, or user logs.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Settings model")
@MainActor
struct SettingsModelTests {
    /// A SettingsModel plus its isolated AppLog, both scoped to a temp root.
    @MainActor
    private final class Environment {
        let root: URL
        let log: AppLog
        let model: SettingsModel

        init(
            appVersion: String = "0.0.0-test",
            onDeviceReset: @escaping () -> Void = {}
        ) throws {
            root = FileManager.default.temporaryDirectory
                .appendingPathComponent("SettingsModelTests-\(UUID().uuidString)", isDirectory: true)
            try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
            log = AppLog(
                store: AppLogStore(
                    directory: root.appendingPathComponent("logs", isDirectory: true),
                    exportDirectory: root.appendingPathComponent("export", isDirectory: true)
                ),
                appVersion: appVersion
            )
            model = SettingsModel(
                bridge: nil,
                appVersion: appVersion,
                dataDirectory: root,
                isStaging: false,
                isFixtureBacked: false,
                onDeviceReset: onDeviceReset,
                appLog: log
            )
        }

        /// Gives the store one persisted record so an export has a segment to copy.
        func seedLog() {
            log.log(.info, .runtime, "settings.model.test")
            log.flush()
        }

        func cleanup() {
            log.close()
            try? FileManager.default.removeItem(at: root)
        }
    }

    @Test("log export starts idle")
    func logExportStartsIdle() throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model

        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)
        #expect(!model.isPreparingLogExport)
        #expect(!model.logExportFailed)
        // No bridge means the model still reports a stable revision.
        #expect(model.coreRevision == "unknown")
    }

    @Test("preparing an export reaches a shareable file and dismissal resets it")
    func prepareThenDismissReturnsToIdle() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()

        let url = try #require(model.logShareURL, "A successful export must stage a share URL")
        #expect(model.state.logExport == .ready(url))
        #expect(FileManager.default.fileExists(atPath: url.path))
        #expect(!model.isPreparingLogExport)
        #expect(!model.logExportFailed)

        model.dismissLogShare()
        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)
    }

    @Test("completeLogShare resets the phase and both reset calls are idempotent")
    func completeLogShareIsIdempotent() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        #expect(model.logShareURL != nil)

        model.completeLogShare(completed: true)
        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)

        // Calling the completion paths again while idle must not change anything.
        model.completeLogShare(completed: false)
        #expect(model.state.logExport == .idle)
        #expect(!model.isPreparingLogExport)
        #expect(!model.logExportFailed)

        model.dismissLogShare()
        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)
    }

    @Test("a new export works after a completed share")
    func retryAfterCompletedShareWorks() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        model.completeLogShare(completed: true)
        #expect(model.state.logExport == .idle)

        await model.prepareLogExport()
        let url = try #require(model.logShareURL, "Re-exporting after a completed share must work")
        #expect(FileManager.default.fileExists(atPath: url.path))
        model.dismissLogShare()
    }

    @Test("a failed export is reported and a retry can succeed")
    func retryAfterFailedExportWorks() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        #expect(model.logShareURL != nil)
        model.dismissLogShare()

        // Without a current log segment the snapshot copy fails, which is the
        // real failure path of AppLogStore.exportSnapshot.
        try FileManager.default.removeItem(at: environment.log.store.currentURL)
        await model.prepareLogExport()
        #expect(model.logExportFailed)
        #expect(model.state.logExport == .failed)
        #expect(model.logShareURL == nil)
        #expect(!model.isPreparingLogExport)

        // Restore a valid segment; the next tap must recover from the failure.
        #expect(FileManager.default.createFile(atPath: environment.log.store.currentURL.path, contents: Data()))
        await model.prepareLogExport()
        let url = try #require(model.logShareURL, "A retry after a failed export must succeed")
        #expect(FileManager.default.fileExists(atPath: url.path))
        #expect(!model.logExportFailed)
        model.dismissLogShare()
    }

    @Test("confirmation opens and cancels cleanly")
    func confirmationOpensAndCancels() throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model

        model.requestConfirmation(.forgetDevice)
        #expect(model.state.pendingConfirmation == .forgetDevice)
        #expect(model.state.phase == .confirming(.forgetDevice))
        #expect(!model.isBusy)

        model.cancelConfirmation()
        #expect(model.state.phase == .idle)
        #expect(model.state.pendingConfirmation == nil)

        // Cancelling while idle is a no-op.
        model.cancelConfirmation()
        #expect(model.state.phase == .idle)
    }

    @Test("destructive actions without a bridge fail without resetting the device")
    func destructiveActionsWithoutBridgeFail() async throws {
        var resetCount = 0
        let environment = try Environment(onDeviceReset: { resetCount += 1 })
        defer { environment.cleanup() }
        let model = environment.model

        model.requestConfirmation(.revokeDevice)
        #expect(model.state.pendingConfirmation == .revokeDevice)
        await model.perform(.revokeDevice)
        #expect(model.state.phase == .idle)
        #expect(model.state.pendingConfirmation == nil)
        #expect(model.state.errorCode == .integrationUnavailable)
        #expect(model.errorKey == .errorIntegrationUnavailable)
        #expect(model.state.statusKey == nil)

        model.requestConfirmation(.forgetDevice)
        await model.perform(.forgetDevice)
        #expect(model.state.phase == .idle)
        #expect(model.state.errorCode == .integrationUnavailable)
        #expect(model.state.statusKey == nil)
        #expect(resetCount == 0, "A failed action must not trigger the device-reset callback")
    }
}
