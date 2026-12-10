// The authoritative Host connection: mapping, seeding, event delivery and the
// single place the app learns whether a Host is reachable.

import Testing
@testable import WhaleRein

@Suite("Host connectivity")
@MainActor
struct HostConnectivityTests {
    @Test("Core states map to one presentation status; nil is never opened")
    func stateMapping() async throws {
        #expect(HostConnectionStatus(state: "connected", code: nil) == .connected)
        #expect(HostConnectionStatus(state: "connecting", code: nil) == .connecting)
        #expect(HostConnectionStatus(state: "reconnecting", code: nil) == .reconnecting)
        #expect(HostConnectionStatus(state: "offline", code: nil) == .offline)
        #expect(HostConnectionStatus(state: "disconnected", code: nil) == .disconnected)
        // A terminal code wins over the raw state: the UI must explain it.
        #expect(
            HostConnectionStatus(state: "offline", code: "revoked")
                == .unavailable("revoked")
        )
        #expect(
            HostConnectionStatus(state: "offline", code: "protocol_version_incompatible")
                == .unavailable("protocol_version_incompatible")
        )

        let model = HostConnectivityModel()
        #expect(model.status(for: "studio-mac") == .unknown)
        #expect(!model.isOnline("studio-mac"))
        let bridge = try AppStateBridge.fixture(Self.fixtureJSON(state: "connected"))
        model.startMonitoring(appState: bridge, hostIds: ["studio-mac"])
        await waitUntil { model.status(for: "studio-mac") == .connected }
        #expect(model.status(for: "studio-mac") == .connected)
        #expect(model.status(for: "studio-mac", fallbackOnline: false) == .connected)
    }

    @Test("Monitoring seeds the shell and follows app-state snapshots")
    func monitoringSeedsAndFollowsSnapshots() async throws {
        let bridge = try AppStateBridge.fixture(Self.fixtureJSON(state: "connecting"))
        let model = HostConnectivityModel()
        model.startMonitoring(appState: bridge, hostIds: ["studio-mac"])

        await waitUntil { model.status(for: "studio-mac") == .connecting }
        #expect(model.status(for: "studio-mac", fallbackOnline: false) == .connecting)

        model.stopMonitoring()
        // The last snapshot stays readable so returning to the foreground can
        // render something until the fresh probe reports.
        #expect(model.status(for: "studio-mac") == .connecting)
    }

    @Test("Reset forgets every snapshot")
    func resetForgetsSnapshots() async throws {
        let bridge = try AppStateBridge.fixture(Self.fixtureJSON(state: "connected"))
        let model = HostConnectivityModel()
        model.startMonitoring(appState: bridge, hostIds: ["studio-mac"])
        await waitUntil { model.status(for: "studio-mac") == .connected }

        model.reset()
        #expect(model.status(for: "studio-mac") == .unknown)
    }

    private static func fixtureJSON(state: String) -> String {
        """
        {"host_id":"studio-mac","active_session":"s-001","sessions":[],
         "host_connection_state":"\(state)"}
        """
    }

    @Test("Directory fallback applies only before the first snapshot")
    func presenceFallbackIsTemporary() async throws {
        let model = HostConnectivityModel()
        // No snapshot yet: the directory's discovery hint is better than a
        // false offline flash.
        #expect(model.status(for: "studio-mac", fallbackOnline: true) == .connected)
        #expect(model.status(for: "studio-mac", fallbackOnline: false) == .offline)

        let bridge = try AppStateBridge.fixture(Self.fixtureJSON(state: "offline"))
        model.startMonitoring(appState: bridge, hostIds: ["studio-mac"])
        await waitUntil { model.status(for: "studio-mac") == .offline }
        // Once the authoritative value exists, presence never overrides it.
        #expect(model.status(for: "studio-mac", fallbackOnline: true) == .offline)
    }

}
