import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Diagnostics model")
@MainActor
struct DiagnosticsModelTests {
    /// A capture fixture for decoration tests; the summary is Core's record.
    private func capture(localHostRefs: [String: String]) -> DiagnosticsCapture {
        DiagnosticsCapture(
            text: "",
            bytes: Data(),
            localHostRefs: localHostRefs,
            appVersion: "test",
            summary: DiagnosticsSummaryView(
                schema: nil,
                capturedAtUnixMs: nil,
                coreVersion: nil,
                protocolVersion: nil,
                address: nil,
                hosts: [],
                lastFailure: nil,
                redactionFields: [],
                fieldNames: []
            )
        )
    }

    @Test("the model publishes Core's structured summary instead of parsing the document")
    func publishesCoreStructuredSummary() async throws {
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = DiagnosticsModel(bridge: bridge, stagingDirectory: directory)

        await model.load()

        let capture = try #require(model.capture)
        let summary = try #require(model.summary)
        // The scenario document is not JSON: a summary can only come from
        // Core's structured projection, never from shell-side parsing.
        #expect(capture.text == "scenario report")
        #expect(summary.schema == "whalerein/diagnostics/v1")
        #expect(summary.capturedAtUnixMs == 1_700_000_500_000)
        #expect(summary.coreVersion == "0.1.0")
        #expect(summary.protocolVersion == nil)
        #expect(summary.address == nil)
        #expect(summary.hosts.map(\.label) == ["host-1"])
        #expect(summary.hosts.map(\.connectionState) == ["connected"])
        #expect(summary.lastFailure == nil)
        #expect(summary.redactionFields == ["host"])
    }

    @Test("a stale share completion does not clear a newer share sheet")
    func staleShareCompletionDoesNotClearNewerShare() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let model = DiagnosticsModel(
            bridge: bridge,
            stagingDirectory: directory
        )

        await model.load()
        #expect(model.canShare)
        await model.share()
        let first = try #require(model.shareFile?.url)
        model.dismissShare()

        await model.share()
        let second = try #require(model.shareFile?.url)
        #expect(first != second)

        model.shareCompleted(completed: true, for: first)

        #expect(model.shareFile?.url == second)
        #expect(FileManager.default.fileExists(atPath: second.path))
        model.dismissShare()
    }

    @Test("diagnostics decoration resolves local Hosts from the loaded Cloud projection")
    func localHostDecorationUsesLoadedProjection() async throws {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "",
          "sessions": [],
          "cloud_signed_in": true,
          "cloud_directory_revoked": true,
          "cloud_directory": [{
            "host_id": "host-cloud",
            "display_name": "Cloud Host",
            "agent_count": 1,
            "connected_clients": 0,
            "summary_observed_at_unix_ms": 1,
            "summary_stale": false,
            "enrolled": true,
            "online": true,
            "presence": "online",
            "observation": "observed",
            "enrollment_state": "enrolled",
            "pairing_eligible": false,
            "device_access": "granted"
          }]
        }
        """)
        let capture = capture(localHostRefs: ["host-1": "host-cloud"])

        let hosts = await bridge.diagnosticsLocalHosts(for: capture)

        #expect(hosts == [
            DiagnosticsLocalHost(label: "host-1", displayName: "Cloud Host", osFamily: nil)
        ])
    }

    @Test("an unavailable Cloud directory does not report an access failure while decorating")
    func unavailableDirectoryDoesNotReportAccessFailure() async throws {
        let bridge = try AppStateBridge.fixture("""
        {
          "host_id": "studio-mac",
          "active_session": "",
          "sessions": [],
          "cloud_signed_in": true,
          "cloud_directory_revoked": true
        }
        """)
        let capture = capture(localHostRefs: ["host-1": "local"])

        let hosts = await bridge.diagnosticsLocalHosts(for: capture)

        #expect(hosts.isEmpty)
        #expect(bridge.shell?.access == AccessState.none)
    }

    @Test("model startup sweeps stale staged reports but keeps recent ones")
    func startupSweepsStaleStagedReports() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let stale = directory.appendingPathComponent("WhaleRein-diagnostics-stale.json")
        let recent = directory.appendingPathComponent("WhaleRein-diagnostics-recent.json")
        try Data("stale".utf8).write(to: stale)
        try Data("recent".utf8).write(to: recent)
        try FileManager.default.setAttributes(
            [.modificationDate: Date().addingTimeInterval(-3 * 24 * 60 * 60)],
            ofItemAtPath: stale.path
        )

        _ = DiagnosticsModel(bridge: nil, stagingDirectory: directory)

        #expect(!FileManager.default.fileExists(atPath: stale.path))
        #expect(FileManager.default.fileExists(atPath: recent.path))
    }

    @Test("reopening diagnostics clears a prior failed share")
    func reopeningClearsPriorShareFailure() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let notADirectory = directory.appendingPathComponent("staging-file")
        try Data("occupied".utf8).write(to: notADirectory)
        let bridge = try AppStateBridge.scenario("sessions.multi-workspace")
        let model = DiagnosticsModel(bridge: bridge, stagingDirectory: notADirectory)

        await model.load()
        await model.share()
        #expect(model.errorKey != nil)

        await model.load()
        #expect(model.errorKey == nil)
        #expect(model.state.share == .none)
    }

    @Test("a held load keeps the loading frame and publishes nothing when cancelled")
    func heldLoadStaysLoadingWhenCancelled() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = DiagnosticsModel(bridge: nil, stagingDirectory: directory)
        var started = false
        model.captureOverride = { _ in
            started = true
            try await Task.sleep(for: .seconds(60))
            throw ShellError(.internal)
        }

        let load = Task { await model.load() }
        while !started {
            await Task.yield()
        }
        #expect(model.state.load == .loading)

        // The snapshot sheet tears the held load down; a cancelled override
        // must leave the loading frame in place instead of publishing a late
        // loaded frame or a stale failure over it.
        load.cancel()
        await load.value

        #expect(model.state.load == .loading)
        #expect(model.capture == nil)
        #expect(model.errorKey == nil)
    }

    @Test("an injected capture loads without a Core bridge and receives the refresh flag")
    func injectedCaptureLoadsWithoutBridge() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("DiagnosticsModelTests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = DiagnosticsModel(bridge: nil, stagingDirectory: directory)
        let fixed = capture(localHostRefs: [:])
        var refreshFlags: [Bool] = []
        model.captureOverride = { refresh in
            refreshFlags.append(refresh)
            return fixed
        }

        await model.load()
        #expect(model.state.load == .loaded)
        #expect(model.capture?.appVersion == "test")
        #expect(model.localHosts.isEmpty)
        #expect(model.canShare)

        await model.refresh()
        #expect(refreshFlags == [false, true])
    }
}
