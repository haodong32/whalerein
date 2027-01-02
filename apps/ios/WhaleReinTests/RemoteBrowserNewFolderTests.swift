// Remote Host browser "New Folder" failures must be visible and recoverable:
// the bridge reports the localized failure instead of swallowing it, and the
// header keeps the row and draft open with an inline error until the user
// edits, retries, closes or the create succeeds.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Remote browser new folder")
@MainActor
struct RemoteBrowserNewFolderTests {
    // MARK: - Bridge error mapping

    @Test("a successful folder create reports no error and keeps the browser usable")
    func createSuccessReturnsNil() async throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-workspace")

        let message = await bridge.createRemoteFolder(named: "docs")

        #expect(message == nil, "an accepted create must not report an error")
        #expect(
            bridge.remoteBrowserPresentation?.canCreateFolder == true,
            "the browser must remain open and usable after a confirmed create"
        )
    }

    @Test("Core's local folder-name validation surfaces localized invalid-input copy")
    func invalidFolderNameReturnsLocalizedMessage() async throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-workspace")
        let expected = ErrorCode.invalidInput.errorKey.string
        #expect(expected == AppStateBridge.localizedBrowserError("invalid_input"))

        for invalid in ["..", "a/b", ".", String(repeating: "a", count: 256)] {
            let message = await bridge.createRemoteFolder(named: invalid)
            #expect(
                message == expected,
                "\(invalid.prefix(12)) must report localized invalid-input copy"
            )
            #expect(message != "invalid_input", "raw wire tokens must never reach the picker")
        }

        #expect(
            bridge.remoteBrowserPresentation?.loadState == .loaded(truncatedTotal: nil),
            "a refused name must leave the loaded listing intact"
        )
    }

    @Test("Host conflict, offline and timeout refusals map to localized folder-create copy")
    func hostRefusalsMapToLocalizedCopy() async throws {
        let bridge = try AppStateBridge.scenario("picker.remote-browser-workspace")
        let cases: [(code: ErrorCode, wire: String)] = [
            (.conflict, "conflict"),
            (.hostOffline, "host_offline"),
            (.timeout, "timeout"),
        ]

        for (index, entry) in cases.enumerated() {
            bridge.dispatchInterceptor = { action, _ in
                guard case .remoteBrowser(let browserAction) = action,
                      case .createFolder = browserAction else { return false }
                throw FfiError.App(AppError(code: entry.code, retryable: index == 0))
            }
            let message = await bridge.createRemoteFolder(named: "docs")
            let expected = AppStateBridge.localizedBrowserError(entry.wire)
            #expect(
                message == expected,
                "\(entry.wire) must use the localized folder-create copy"
            )
            #expect(message == entry.code.errorKey.string)
            #expect(message != entry.wire, "raw wire tokens must never reach the picker")
        }
        bridge.dispatchInterceptor = nil
    }

    // MARK: - New Folder row state

    @Test("a failed create keeps the New Folder row open with the draft and inline error for retry")
    func failureKeepsRowOpenForRetry() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("docs")
        #expect(model.canSubmit)

        let gate = FolderCreateGate()
        var receivedNames: [String] = []
        let create: @MainActor (String) async -> String? = { name in
            receivedNames.append(name)
            await gate.wait()
            return ErrorCode.conflict.errorKey.string
        }
        let task = Task { await model.submit(create: create) }
        #expect(await gate.waitUntilEntered(), "the create dispatch must be in flight")
        #expect(model.isCreating, "Create must report an in-flight create")
        #expect(!model.canSubmit, "Create cannot be tapped again while the create is in flight")
        #expect(model.isShowingRow, "the New Folder row must stay open while creating")
        #expect(model.draft == "docs")
        gate.release()
        await task.value

        #expect(receivedNames == ["docs"])
        #expect(!model.isCreating)
        #expect(model.isShowingRow, "a failed create must not close the row as if it succeeded")
        #expect(
            model.draft == "docs",
            "the user's draft must survive the failure so it can be edited or retried"
        )
        #expect(model.errorMessage == ErrorCode.conflict.errorKey.string)
        #expect(model.canSubmit, "retry must be enabled after the failure settles")
    }

    @Test("editing clears the inline error and a successful retry closes and clears the row")
    func editClearsErrorAndRetrySucceeds() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("..")
        await model.submit { _ in ErrorCode.invalidInput.errorKey.string }

        #expect(model.isShowingRow, "a validation failure must leave the row open")
        #expect(model.draft == "..")
        #expect(model.errorMessage == ErrorCode.invalidInput.errorKey.string)

        model.updateDraft("docs")
        #expect(model.errorMessage == nil, "editing the name must clear the stale error")
        #expect(model.canSubmit)

        var attempts: [String] = []
        await model.submit { name in
            attempts.append(name)
            return nil
        }
        #expect(attempts == ["docs"])
        #expect(model.errorMessage == nil)
        #expect(!model.isShowingRow, "a successful create closes the New Folder row")
        #expect(model.draft.isEmpty, "a successful create clears the draft")
        #expect(!model.isCreating)
    }

    @Test("closing or navigating clears a stale error while only success clears the draft")
    func closeAndNavigationClearErrorButKeepDraft() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("docs")
        await model.submit { _ in ErrorCode.timeout.errorKey.string }
        #expect(model.errorMessage == ErrorCode.timeout.errorKey.string)
        #expect(model.draft == "docs")

        model.navigationDidChange()
        #expect(model.errorMessage == nil, "navigation clears an error from the previous directory")
        #expect(model.draft == "docs", "navigation must not silently clear the user's draft")
        #expect(model.isShowingRow)

        await model.submit { _ in ErrorCode.hostOffline.errorKey.string }
        #expect(model.errorMessage == ErrorCode.hostOffline.errorKey.string)
        model.closeRow()
        #expect(!model.isShowingRow)
        #expect(model.errorMessage == nil, "closing the row clears the inline error")
        #expect(model.draft == "docs", "closing a failed row keeps the draft; only success clears it")

        model.openRow()
        #expect(model.draft == "docs")
        #expect(model.errorMessage == nil, "reopening the row starts without stale feedback")
    }

    @Test("a navigation while a create is in flight clears the error and ignores the stale failure")
    func navigationDuringInFlightIgnoresStaleFailure() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("docs")
        let gate = FolderCreateGate()
        let task = Task {
            await model.submit { _ in
                await gate.wait()
                return ErrorCode.conflict.errorKey.string
            }
        }
        #expect(await gate.waitUntilEntered())
        #expect(model.isCreating)
        #expect(!model.canSubmit)

        model.navigationDidChange()
        #expect(!model.isCreating, "navigation detaches the in-flight attempt")
        #expect(model.errorMessage == nil)

        gate.release()
        await task.value
        #expect(model.errorMessage == nil, "a stale failure must not surface in the new directory")
        #expect(model.draft == "docs", "the detached attempt must not clear or rewrite the draft")
        #expect(model.isShowingRow)
    }

    @Test("a whitespace-only name cannot be submitted and the row stays put")
    func whitespaceNameIsNotSubmitted() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("   \n ")
        #expect(!model.canSubmit)

        var calls = 0
        await model.submit { _ in
            calls += 1
            return nil
        }
        #expect(calls == 0)
        #expect(model.isShowingRow)
        #expect(model.errorMessage == nil)
    }

    @Test("a padded name is trimmed before dispatch while the failed draft keeps its input")
    func paddedNameIsTrimmedBeforeDispatch() async {
        let model = RemoteFolderCreationModel()
        model.openRow()
        model.updateDraft("  docs  ")
        var received: [String] = []
        await model.submit { name in
            received.append(name)
            return ErrorCode.conflict.errorKey.string
        }
        #expect(received == ["docs"])
        #expect(model.draft == "  docs  ")
        #expect(model.isShowingRow)
    }

    // MARK: - Header presentation wiring

    @Test("the header renders the inline error and only the model closes or clears the New Folder row")
    func headerWiresInlineErrorPresentation() throws {
        let header = try appSource("Views/RemoteFileBrowserHeaderView.swift")
        #expect(header.contains("folderCreation.errorMessage"))
        #expect(
            header.contains(".accessibilityIdentifier(\"remoteBrowser.newFolderError\")"),
            "the inline error must carry a stable accessible identifier"
        )
        #expect(header.contains(".foregroundStyle(.red)"), "the error must keep danger semantics")
        #expect(
            header.contains("Image(systemName: \"exclamationmark.triangle.fill\")"),
            "the error must pair color with an icon and text"
        )
        #expect(
            header.contains(".disabled(!folderCreation.canSubmit)"),
            "Create must stay disabled while a create is in flight"
        )
        #expect(header.contains("await folderCreation.submit(create: onCreateFolder)"))
        #expect(
            !header.contains("newFolderDraft = \"\""),
            "the header must not clear the draft before Core confirms the create"
        )
        #expect(
            !header.contains("showsNewFolder = false"),
            "the header must not close the row before Core confirms the create"
        )
    }

    private func appSource(_ relativePath: String) throws -> String {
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
}

/// One-shot async gate for the New Folder model tests.
@MainActor
private final class FolderCreateGate {
    private var continuations: [CheckedContinuation<Void, Never>] = []
    private var released = false
    private(set) var entered = false

    func wait() async {
        entered = true
        if released { return }
        await withCheckedContinuation { continuation in
            continuations.append(continuation)
        }
    }

    func waitUntilEntered(timeout: Duration = .seconds(5)) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        while ContinuousClock.now < deadline {
            if entered { return true }
            await Task.yield()
        }
        return entered
    }

    func release() {
        released = true
        let waiting = continuations
        continuations = []
        for continuation in waiting {
            continuation.resume()
        }
    }
}
