// Tests for HostConnectionStatus display mapping and AppStateBridge host status reads.

import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Host connectivity bridge")
@MainActor
struct HostConnectivityTests {
    @Test("HostConnectionStatus maps every typed Core connection state")
    func mapsTypedConnectionStates() {
        #expect(HostConnectionStatus(connection: .connected, code: nil) == .connected)
        #expect(HostConnectionStatus(connection: .connected, code: nil).isOnline)
        #expect(HostConnectionStatus(connection: .connecting, code: nil) == .connecting)
        #expect(HostConnectionStatus(connection: .reconnecting, code: nil) == .reconnecting)
        #expect(HostConnectionStatus(connection: .offline, code: nil) == .offline)
        #expect(HostConnectionStatus(connection: .disconnected, code: nil) == .disconnected)
        #expect(HostConnectionStatus(connection: .neverOpened, code: nil) == .unknown)
        #expect(
            HostConnectionStatus(connection: .revoked, code: nil)
                == .unavailable("revoked")
        )
        // A terminal code reported by Core keeps precedence over the state.
        #expect(
            HostConnectionStatus(connection: .disconnected, code: "REVOKED")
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

    @Test("ConnectionPresentation projects each Host state into one shared tier")
    func mapsConnectionPresentation() {
        #expect(
            ConnectionPresentation.host(.connected, agentCount: 2, showingCached: false)
                == .healthy(agentCount: 2)
        )
        #expect(
            ConnectionPresentation.host(.degraded, agentCount: 1, showingCached: true)
                == .degraded(agentCount: 1)
        )
        #expect(
            ConnectionPresentation.host(.unknown, agentCount: 0, showingCached: false) == .connecting
        )
        #expect(
            ConnectionPresentation.host(.connecting, agentCount: 0, showingCached: false) == .connecting
        )
        #expect(
            ConnectionPresentation.host(.reconnecting, agentCount: 0, showingCached: false) == .reconnecting
        )
        #expect(
            ConnectionPresentation.host(.offline, agentCount: 0, showingCached: true)
                == .hostOffline(cached: true)
        )
        #expect(
            ConnectionPresentation.host(.disconnected, agentCount: 0, showingCached: false)
                == .hostOffline(cached: false)
        )
        #expect(
            ConnectionPresentation.host(.unavailable("revoked"), agentCount: 0, showingCached: false)
                == .terminal(code: "revoked")
        )
        #expect(ConnectionPresentation.healthy(agentCount: 1).isHealthy)
        #expect(!ConnectionPresentation.reconnecting.isHealthy)
        #expect(!ConnectionPresentation.agentOffline(name: "DSH").isHealthy)
    }
}
