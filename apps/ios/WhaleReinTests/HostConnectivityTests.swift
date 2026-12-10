// Tests for HostConnectionStatus display mapping and AppStateBridge host status reads.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Host connectivity bridge")
@MainActor
struct HostConnectivityTests {
    @Test("HostConnectionStatus parses Core connection states and terminal codes")
    func parsesStatesAndCodes() {
        #expect(HostConnectionStatus(state: "connected", code: nil) == .connected)
        #expect(HostConnectionStatus(state: "connected", code: nil).isOnline)
        #expect(HostConnectionStatus(state: "degraded", code: nil) == .degraded)
        #expect(HostConnectionStatus(state: "degraded", code: nil).isOnline)
        #expect(HostConnectionStatus(state: "connecting", code: nil) == .connecting)
        #expect(HostConnectionStatus(state: "reconnecting", code: nil) == .reconnecting)
        #expect(HostConnectionStatus(state: "offline", code: nil) == .offline)
        #expect(HostConnectionStatus(state: "disconnected", code: nil) == .disconnected)
        #expect(HostConnectionStatus(state: "unknown_future", code: nil) == .unknown)
        #expect(
            HostConnectionStatus(state: "disconnected", code: "REVOKED")
                == .unavailable("revoked")
        )
    }

    @Test("HostConnectionStatus maps symbols and presence keys")
    func mapsSymbolsAndPresenceKeys() {
        #expect(HostConnectionStatus.connected.symbol == "desktopcomputer")
        #expect(HostConnectionStatus.unavailable("revoked").symbol == "exclamationmark.triangle")
        #expect(HostConnectionStatus.offline.symbol == "wifi.slash")
        #expect(HostConnectionStatus.connected.presenceKey == .hostsOnline)
        #expect(HostConnectionStatus.connecting.presenceKey == .conversationConnectionConnecting)
        #expect(HostConnectionStatus.reconnecting.presenceKey == .conversationConnectionReconnecting)
        #expect(HostConnectionStatus.offline.presenceKey == .hostsOffline)
    }

    @Test("AppStateBridge falls back to presence hint before a host snapshot exists")
    func fallbackWhenNoSnapshot() throws {
        let bridge = try AppStateBridge.scenario("conversation.idle-ready")
        #expect(!bridge.hasHostSnapshot("missing-host"))
        #expect(bridge.hostStatus(for: "missing-host") == .unknown)
        #expect(bridge.hostStatus(for: "missing-host", fallbackOnline: true) == .connected)
        #expect(bridge.hostStatus(for: "missing-host", fallbackOnline: false) == .offline)
    }
}
