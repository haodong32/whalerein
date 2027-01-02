// Composer attachment intake: a pick that is still encoding when the user
// switches sessions must never bind its chip to whichever conversation happens
// to be open when the encoding finishes, and a pick whose chat was left must
// not vanish silently. The harness gates the JPEG pipeline so the test controls
// exactly when staging completes, then moves the open conversation while the
// pick is in flight.

import XCTest
@testable import WhaleRein

@MainActor
final class ComposerAttachmentIntakeTests: XCTestCase {
    private var harness: Harness!
    private var bridge: AppStateBridge!

    override func setUp() async throws {
        try await super.setUp()
        harness = try Harness()
        bridge = try AppStateBridge.scenario("sessions.multi-workspace")
    }

    override func tearDown() async throws {
        bridge = nil
        harness?.remove()
        harness = nil
        try await super.tearDown()
    }

    // MARK: - Tests

    func testPickThatOutlivesItsSessionNeverBindsToTheNewConversation() async throws {
        let gate = EncoderGate()
        let staging = harness.staging(gate: gate)
        let intake = ComposerAttachmentIntake(staging: staging)
        let sessionA = try await open("session-a")
        wire(intake, scope: sessionA)

        let stagingTask = Task { await intake.stagePastedImage(Self.plainImage()) }
        let reachedEncoder = await waitUntil { gate.entered }
        XCTAssertTrue(reachedEncoder, "staging must reach the gated encoder")

        // The user switches to another session while the pick is still encoding.
        _ = try await open("session-b")
        XCTAssertEqual(bridge.openSessionId, "session-b")

        gate.release()
        await stagingTask.value
        await settle()

        XCTAssertEqual(
            bridge.conversation?.draftLocalUploads.count,
            0,
            "the pick from session-a must not land in session-b's draft"
        )
        XCTAssertNotNil(
            intake.failure,
            "an attachment dropped by the session switch must surface the attachment-failure alert"
        )
        XCTAssertEqual(
            harness.stagedFileCount(),
            0,
            "a discarded pick must not leave its staged bytes behind for the weekly sweep"
        )

        let reopenedA = try await open("session-a")
        XCTAssertEqual(reopenedA.sessionId, "session-a")
        XCTAssertEqual(
            bridge.conversation?.draftLocalUploads.count,
            0,
            "session-a must not gain a chip it never received"
        )
        XCTAssertFalse(intake.isStaging)
    }

    func testPickThatOutlivesItsClosedChatReportsFailureAndDropsBytes() async throws {
        let gate = EncoderGate()
        let staging = harness.staging(gate: gate)
        let intake = ComposerAttachmentIntake(staging: staging)
        let sessionA = try await open("session-a")
        wire(intake, scope: sessionA)

        let stagingTask = Task { await intake.stagePastedImage(Self.plainImage()) }
        let reachedEncoder = await waitUntil { gate.entered }
        XCTAssertTrue(reachedEncoder, "staging must reach the gated encoder")

        // The user leaves the chat before the pick finishes encoding.
        bridge.closeConversation()
        let closed = await waitUntil { self.bridge.openSessionId.isEmpty }
        XCTAssertTrue(closed, "the conversation must be closed before staging completes")

        gate.release()
        await stagingTask.value
        await settle()

        XCTAssertEqual(
            intake.failure,
            .stagingFailed,
            "leaving the chat must surface the attachment-failure alert instead of dropping the pick"
        )
        XCTAssertEqual(harness.stagedFileCount(), 0, "the dropped pick must delete its staged bytes")
        XCTAssertFalse(intake.isStaging)
    }

    func testPickThatStaysInItsSessionStillStagesIntoTheDraft() async throws {
        let gate = EncoderGate()
        let staging = harness.staging(gate: gate)
        let intake = ComposerAttachmentIntake(staging: staging)
        let sessionA = try await open("session-a")
        wire(intake, scope: sessionA)

        let stagingTask = Task { await intake.stagePastedImage(Self.plainImage()) }
        let reachedEncoder = await waitUntil { gate.entered }
        XCTAssertTrue(reachedEncoder)
        gate.release()
        await stagingTask.value

        let staged = await waitUntil { (self.bridge.conversation?.draftLocalUploads.count ?? 0) == 1 }
        XCTAssertTrue(staged, "a pick that stays in its session must reach the draft")
        XCTAssertNil(intake.failure)
        XCTAssertEqual(harness.stagedFileCount(), 1)
        XCTAssertFalse(intake.isStaging)
    }

    func testPickThatOutlivesReopenedSameSessionIsRejectedByCoreGeneration() async throws {
        let gate = EncoderGate()
        let staging = harness.staging(gate: gate)
        let intake = ComposerAttachmentIntake(staging: staging)
        let sessionA = try await open("session-a")
        wire(intake, scope: sessionA)

        let stagingTask = Task { await intake.stagePastedImage(Self.plainImage()) }
        let reachedEncoder = await waitUntil { gate.entered }
        XCTAssertTrue(reachedEncoder, "staging must reach the gated encoder")

        // Close and reopen the SAME session while encoding is still in flight.
        // Core advances ConversationSnapshot.generation, so dispatchScoped must
        // reject the stale opening even though hostId/sessionId match.
        bridge.closeConversation()
        let closed = await waitUntil { self.bridge.openSessionId.isEmpty }
        XCTAssertTrue(closed)
        _ = try await open("session-a")
        XCTAssertEqual(bridge.openSessionId, "session-a")

        gate.release()
        await stagingTask.value
        await settle()

        XCTAssertEqual(
            bridge.conversation?.draftLocalUploads.count,
            0,
            "a stale pick must not bind to a reopened opening of the same session"
        )
        XCTAssertEqual(intake.failure, .stagingFailed)
        XCTAssertEqual(harness.stagedFileCount(), 0)
        XCTAssertFalse(intake.isStaging)
    }

    // MARK: - Files picker cancellation vs failure

    func testCancelledFilesPickerShowsNoAttachmentError() async throws {
        let intake = ComposerAttachmentIntake(staging: harness.staging(gate: EncoderGate()))

        await intake.stageFileSelection(.failure(
            NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError)
        ))

        XCTAssertNil(
            intake.failure,
            "dismissing the Files picker is a cancel, not an unreadable-file error"
        )
        XCTAssertFalse(intake.isStaging)
        XCTAssertEqual(harness.stagedFileCount(), 0)
    }

    func testGenuineFilesPickerFailuresStillReportUnreadableFile() async throws {
        let intake = ComposerAttachmentIntake(staging: harness.staging(gate: EncoderGate()))

        await intake.stageFileSelection(.failure(
            NSError(domain: NSCocoaErrorDomain, code: NSFileReadNoPermissionError)
        ))
        XCTAssertEqual(
            intake.failure,
            .unreadableFile,
            "a permission failure must still surface the unreadable-file alert"
        )

        intake.clearFailure()
        await intake.stageFileSelection(.failure(
            NSError(domain: NSCocoaErrorDomain, code: NSFileReadNoSuchFileError)
        ))
        XCTAssertEqual(
            intake.failure,
            .unreadableFile,
            "a missing picked file must still surface the unreadable-file alert"
        )

        intake.clearFailure()
        await intake.stageFileSelection(.failure(
            NSError(domain: "WhaleReinTests.UnknownPicker", code: 7)
        ))
        XCTAssertEqual(
            intake.failure,
            .unreadableFile,
            "an unknown picker failure must keep the generic unreadable-file copy"
        )
        XCTAssertFalse(intake.isStaging)
        XCTAssertEqual(harness.stagedFileCount(), 0)
    }

    func testSuccessfulFilesPickerStagesSelectedFileIntoDraft() async throws {
        let intake = ComposerAttachmentIntake(staging: harness.staging(gate: EncoderGate()))
        let sessionA = try await open("session-a")
        wire(intake, scope: sessionA)
        let source = harness.directory.appendingPathComponent("notes.txt")
        try Data("hello from Files".utf8).write(to: source)

        await intake.stageFileSelection(.success([source]))

        XCTAssertNil(intake.failure, "a successful pick must not raise the attachment error")
        let staged = await waitUntil {
            (self.bridge.conversation?.draftLocalUploads.count ?? 0) == 1
        }
        XCTAssertTrue(staged, "a successful Files pick must still reach the Core draft")
        XCTAssertEqual(bridge.conversation?.draftLocalUploads.first?.name, "notes.txt")
        XCTAssertEqual(harness.stagedFileCount(), 1)
        XCTAssertFalse(intake.isStaging)
    }

    // MARK: - Production wiring

    /// Mirrors `ComposerView.onAppear`: capture Core's open conversation target
    /// at pick time and forward the staged path through Core's `dispatchScoped`.
    private func wire(
        _ intake: ComposerAttachmentIntake,
        scope: (hostId: String, sessionId: String, title: String)
    ) {
        intake.captureTarget = { [weak bridge] in
            bridge?.captureConversationTarget(hostId: scope.hostId, sessionId: scope.sessionId)
        }
        intake.onStaged = { [weak bridge] upload, target in
            guard let bridge, let target else { return false }
            return await bridge.stageLocalUpload(upload, in: target)
        }
    }

    // MARK: - Helpers

    private func open(
        _ sessionId: String
    ) async throws -> (hostId: String, sessionId: String, title: String) {
        let hostId = try XCTUnwrap(bridge.shell?.hosts.first?.hostId)
        await bridge.loadSessions(hostId: hostId)
        let row = try XCTUnwrap(bridge.sessionRows.first { $0.sessionId == sessionId })
        await bridge.openConversation(hostId: row.hostId, sessionId: row.sessionId, title: row.title)
        return (row.hostId, row.sessionId, row.title)
    }

    /// Lets the fire-and-forget dispatch task that forwards the staged upload
    /// settle before the assertions run.
    private func settle() async {
        for _ in 0..<20 { await Task.yield() }
        try? await Task.sleep(nanoseconds: 50_000_000)
    }

    private func waitUntil(
        timeout: TimeInterval = 5,
        _ predicate: @MainActor () -> Bool
    ) async -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while !predicate() {
            if Date() >= deadline { return false }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        return true
    }

    private static func plainImage() -> UIImage {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let renderer = UIGraphicsImageRenderer(
            size: CGSize(width: 32, height: 32),
            format: format
        )
        return renderer.image { context in
            UIColor.systemTeal.setFill()
            context.fill(CGRect(x: 0, y: 0, width: 32, height: 32))
        }
    }
}

// MARK: - Harness

/// Blocks the image pipeline until the test releases it, so the session switch
/// happens inside the encoding window deterministically.
private final class EncoderGate: @unchecked Sendable {
    private let releaseSemaphore = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var hasEntered = false

    func encodeJPEG(_ data: Data?, _ image: UIImage?, _ maxBytes: Int) -> Data? {
        lock.lock()
        hasEntered = true
        lock.unlock()
        releaseSemaphore.wait()
        return Data([0xFF, 0xD8, 0xFF, 0xD9])
    }

    /// Whether the encoder has been reached. Purely diagnostic.
    var entered: Bool {
        lock.lock()
        defer { lock.unlock() }
        return hasEntered
    }

    func release() {
        releaseSemaphore.signal()
    }
}

@MainActor
private final class Harness {
    let directory: URL

    init() throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ComposerAttachmentIntakeTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    var stagingRoot: URL {
        directory.appendingPathComponent(LocalUploadStaging.directoryName, isDirectory: true)
    }

    func staging(gate: EncoderGate) -> LocalUploadStaging {
        LocalUploadStaging(
            rootDirectory: stagingRoot,
            encodeJPEG: { data, image, maxBytes in
                gate.encodeJPEG(data, image, maxBytes)
            }
        )
    }

    func stagedFileCount() -> Int {
        (try? FileManager.default.contentsOfDirectory(
            at: stagingRoot,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        ))?.count ?? 0
    }

    func remove() {
        try? FileManager.default.removeItem(at: directory)
    }
}
