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
        #expect(model.logShareID == nil)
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
        let id = try #require(model.logShareID)
        #expect(model.state.logExport == .ready(id: id, url: url))
        #expect(FileManager.default.fileExists(atPath: url.path))
        #expect(!model.isPreparingLogExport)
        #expect(!model.logExportFailed)

        model.dismissLogShare()
        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)
        #expect(
            !FileManager.default.fileExists(atPath: url.path),
            "dismissing the share must remove the staged log snapshot"
        )
    }

    @Test("completeLogShare resets the phase and both reset calls are idempotent")
    func completeLogShareIsIdempotent() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        let url = try #require(model.logShareURL)
        let id = try #require(model.logShareID)
        #expect(FileManager.default.fileExists(atPath: url.path))

        model.completeLogShare(completed: true, id: id)
        #expect(model.state.logExport == .idle)
        #expect(model.logShareURL == nil)
        #expect(!FileManager.default.fileExists(atPath: url.path))

        // Calling the completion paths again while idle must not change anything.
        model.completeLogShare(completed: false, id: id)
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
        let id = try #require(model.logShareID)
        model.completeLogShare(completed: true, id: id)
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

        // Force a real export failure: a file where the staging directory
        // belongs makes the snapshot write fail without touching the log
        // segments (a missing segment is a valid empty export).
        let exportDirectory = environment.root.appendingPathComponent("export", isDirectory: true)
        try? FileManager.default.removeItem(at: exportDirectory)
        try Data("blocked".utf8).write(to: exportDirectory)
        await model.prepareLogExport()
        #expect(model.logExportFailed)
        if case .failed = model.state.logExport {
            // Expected.
        } else {
            Issue.record("expected a failed export phase, got \(model.state.logExport)")
        }
        #expect(model.logShareURL == nil)
        #expect(model.logShareID == nil)
        #expect(!model.isPreparingLogExport)

        // Unblock the staging directory; the next tap must recover from the failure.
        try FileManager.default.removeItem(at: exportDirectory)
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

    @Test("reopening device management clears a previous failure outcome")
    func clearOutcomeClearsPreviousFailure() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model

        model.requestConfirmation(.revokeDevice)
        await model.perform(.revokeDevice)
        #expect(model.errorKey == .errorIntegrationUnavailable)

        model.clearOutcome()
        #expect(model.errorKey == nil)
        #expect(model.state.errorCode == nil)
        #expect(model.statusKey == nil)
        #expect(model.state.phase == .idle)
    }

    @Test("dismissing while a log export is in flight removes its late staged file")
    func dismissDuringExportRemovesLateFile() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        let staged = environment.root.appendingPathComponent("late-export.json")
        model.logExportOverride = {
            try await Task.sleep(for: .milliseconds(50))
            try Data("log".utf8).write(to: staged)
            return staged
        }

        let task = Task { await model.prepareLogExport() }
        while !model.isPreparingLogExport {
            await Task.yield()
        }
        model.dismissLogShare()
        await task.value

        #expect(!FileManager.default.fileExists(atPath: staged.path))
        #expect(model.logShareURL == nil)
    }

    @Test("an older export result cannot finish a newer preparation")
    func overlappingPreparationKeepsNewerExport() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        let first = environment.root.appendingPathComponent("export-a.json")
        let second = environment.root.appendingPathComponent("export-b.json")
        var calls = 0
        var releaseFirst: CheckedContinuation<Void, Never>?
        var releaseSecond: CheckedContinuation<Void, Never>?
        model.logExportOverride = {
            calls += 1
            if calls == 1 {
                await withCheckedContinuation { continuation in
                    releaseFirst = continuation
                }
                try Data("first".utf8).write(to: first)
                return first
            }
            await withCheckedContinuation { continuation in
                releaseSecond = continuation
            }
            try Data("second".utf8).write(to: second)
            return second
        }

        let older = Task { await model.prepareLogExport() }
        while releaseFirst == nil {
            await Task.yield()
        }
        model.dismissLogShare()
        let newer = Task { await model.prepareLogExport() }
        while releaseSecond == nil {
            await Task.yield()
        }

        releaseFirst?.resume()
        await older.value
        #expect(model.isPreparingLogExport)
        #expect(model.logShareID == nil)
        // The stale result arrives while the newer preparation is still in
        // flight, so its unique file cannot be removed until that preparation
        // settles and its path is known.
        #expect(model.logShareURL != first)
        #expect(
            FileManager.default.fileExists(atPath: first.path),
            "the stale file stays until the newer preparation settles"
        )

        releaseSecond?.resume()
        await newer.value
        let id = try #require(model.logShareID)
        #expect(model.logShareURL == second)
        #expect(FileManager.default.fileExists(atPath: second.path))
        #expect(
            !FileManager.default.fileExists(atPath: first.path),
            "a superseded export must not leave its staged snapshot behind"
        )
        model.completeLogShare(completed: true, id: id)
    }

    @Test("an older export result cannot delete a newer preparation's shared staging file")
    func overlappingPreparationWithSharedStagingPathKeepsNewerFile() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        let shared = environment.root.appendingPathComponent("shared-export.jsonl")
        var calls = 0
        var releaseFirst: CheckedContinuation<Void, Never>?
        var releaseSecond: CheckedContinuation<Void, Never>?
        model.logExportOverride = {
            calls += 1
            if calls == 1 {
                try Data("first".utf8).write(to: shared)
                await withCheckedContinuation { releaseFirst = $0 }
                return shared
            }
            try Data("second".utf8).write(to: shared)
            await withCheckedContinuation { releaseSecond = $0 }
            return shared
        }

        let older = Task { await model.prepareLogExport() }
        while releaseFirst == nil {
            await Task.yield()
        }
        model.dismissLogShare()
        let newer = Task { await model.prepareLogExport() }
        while releaseSecond == nil {
            await Task.yield()
        }

        releaseFirst?.resume()
        await older.value
        #expect(model.isPreparingLogExport)
        #expect(FileManager.default.fileExists(atPath: shared.path))

        releaseSecond?.resume()
        await newer.value
        let id = try #require(model.logShareID)
        #expect(model.logShareURL == shared)
        #expect(FileManager.default.fileExists(atPath: shared.path))
        model.completeLogShare(completed: true, id: id)
    }

    @Test("a stale share completion does not clear a newer export")
    func staleShareCompletionDoesNotClearNewerExport() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        #expect(model.logShareURL != nil)
        let firstID = try #require(model.logShareID)

        let next = environment.root.appendingPathComponent("next-export.json")
        model.logExportOverride = {
            try await Task.sleep(for: .milliseconds(50))
            try Data("next".utf8).write(to: next)
            return next
        }
        let task = Task { await model.prepareLogExport() }
        while !model.isPreparingLogExport {
            await Task.yield()
        }

        model.completeLogShare(completed: true, id: firstID)
        await task.value

        #expect(model.logShareURL == next)
        #expect(FileManager.default.fileExists(atPath: next.path))
        model.dismissLogShare()
    }

    @Test("a stale share completion from an older sequence cannot clear a ready export")
    func staleShareCompletionSequenceDoesNotClearReadyExport() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        environment.seedLog()

        await model.prepareLogExport()
        let firstSequence = try #require(model.logShareID)

        await model.prepareLogExport()
        let secondSequence = try #require(model.logShareID)
        #expect(secondSequence > firstSequence)

        model.completeLogShare(completed: true, id: firstSequence)

        #expect(model.logShareID == secondSequence)
        #expect(model.logShareURL != nil)
        #expect(FileManager.default.fileExists(atPath: try #require(model.logShareURL).path))
        model.dismissLogShare()
    }

    @Test("dismissing after a failed log export clears the failure feedback")
    func dismissAfterFailureClearsFeedback() async throws {
        let environment = try Environment()
        defer { environment.cleanup() }
        let model = environment.model
        model.logExportOverride = {
            throw SessionServiceError(.timeout)
        }

        await model.prepareLogExport()
        #expect(model.logExportFailed)

        model.dismissLogShare()
        #expect(!model.logExportFailed)
        #expect(model.state.logExport == .idle)
    }

    @Test("device management presents working state only while performing")
    func deviceManagementWorkingPresentation() {
        #expect(SettingsDeviceManagementPresentation.progressKey(for: .idle) == nil)
        #expect(SettingsDeviceManagementPresentation.progressKey(
            for: .confirming(.forgetDevice)
        ) == nil)
        #expect(SettingsDeviceManagementPresentation.progressKey(
            for: .performing(.forgetDevice)
        ) == .settingsDeviceManagementWorking)
        #expect(SettingsDeviceManagementPresentation.isActionDisabled(
            phase: .performing(.revokeDevice)
        ))
        #expect(!SettingsDeviceManagementPresentation.isActionDisabled(phase: .idle))
    }
}
