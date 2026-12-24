// Presentation consumption of Core's Cloud directory classification.
//
// Core owns the truth table (`CloudHostAccess::classify`, covered by a
// table-driven Rust test) and projects the typed value on every snapshot. The
// shell now renders that generated value directly, so this suite pins the
// projection passthrough and the landing rule's consumer instead of a mapping.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud directory access")
@MainActor
struct CloudDirectoryAccessTests {
    @Test("Core's typed access classification reaches the Cloud projection verbatim")
    func carriesTheCoreClassification() throws {
        func projection(deviceAccess: String, enrollmentState: String, enrolled: Bool) throws
            -> CloudDirectoryHostEntry {
            let bridge = try AppStateBridge.fixture("""
            {
              "host_id": "studio-mac",
              "active_session": "",
              "cloud_signed_in": true,
              "sessions": [],
              "cloud_directory": [{
                "host_id": "host",
                "display_name": "Host",
                "agent_count": 0,
                "connected_clients": 0,
                "summary_observed_at_unix_ms": 0,
                "summary_stale": false,
                "enrolled": \(enrolled),
                "online": true,
                "presence": "online",
                "observation": "observed",
                "enrollment_state": "\(enrollmentState)",
                "pairing_eligible": true,
                "device_access": "\(deviceAccess)"
              }]
            }
            """)
            return try #require(bridge.cloudProjection.directory.first)
        }

        // A confirmed grant opens directly and keeps the online bit.
        #expect(try projection(deviceAccess: "ready", enrollmentState: "enrolled", enrolled: true)
            .access == .authorized(online: true))
        // An absent grant on a pairing-eligible computer requires connect.
        #expect(try projection(deviceAccess: "absent", enrollmentState: "enrolled", enrolled: true)
            .access == .eligible(online: true))
        // Enrollment disabled: Core projects unavailable regardless of the grant.
        #expect(
            try projection(
                deviceAccess: "granted",
                enrollmentState: "enrollment_disabled",
                enrolled: true
            ).access == .unavailable
        )
        // A revoked grant cannot be opened.
        #expect(try projection(deviceAccess: "revoked", enrollmentState: "enrolled", enrolled: true)
            .access == .unavailable)
    }

    @MainActor
    @Test("an unavailable directory row never opens a computer")
    func unavailableRowsDoNotOpen() {
        let host = CloudTestFixtures.host(id: "host-a", access: "revoked")
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.hosts = [host]
        fake.directoryFresh = true
        let cloud = CloudTestFixtures.model(fake)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        cloud.directory.openHost(host)

        #expect(opened.isEmpty, "only an authorized row may open a computer")
    }
}

/// The landing decision is Core's. These tests script each `CloudLandingAction`
/// the projection can carry and assert the presentation performs exactly that
/// action — and nothing when Core says the picker.
@Suite("Cloud landing projection")
@MainActor
struct CloudLandingProjectionTests {
    private func model(
        landing: CloudLandingAction,
        hosts: [CloudDirectoryHostEntry]
    ) -> (cloud: CloudSignInModel, fake: ScriptedCloud) {
        let fake = ScriptedCloud()
        fake.account = CloudTestFixtures.account
        fake.landingOverride = landing
        fake.connectGateEnabled = false
        fake.hosts = hosts
        let cloud = CloudTestFixtures.model(fake)
        return (cloud, fake)
    }

    @Test("Core's openAuthorized landing opens that computer without a connect")
    func openAuthorizedLandingOpens() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = model(landing: .openAuthorized(hostId: "host-a"), hosts: [host])
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened == ["host-a"])
        #expect(cloud.autoOpenedHostId == "host-a")
        #expect(fake.connectHostIds.isEmpty)
    }

    @Test("Core's autoConnect landing connects that computer and opens the confirmed row")
    func autoConnectLandingConnects() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "none")
        let (cloud, fake) = model(landing: .autoConnect(hostId: "host-a"), hosts: [host])
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(fake.connectHostIds == ["host-a"])
        #expect(opened == ["host-a"])
    }

    @Test("Core's showPicker landing performs no action")
    func showPickerLandingDoesNothing() async throws {
        let hosts = [
            CloudTestFixtures.host(id: "host-a", access: "ready"),
            CloudTestFixtures.host(id: "host-b", access: "none"),
        ]
        let (cloud, fake) = model(landing: .showPicker, hosts: hosts)
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.restore()

        #expect(opened.isEmpty)
        #expect(fake.connectHostIds.isEmpty)
        #expect(cloud.directory.state.hosts.count == 2)
    }

    @Test("a stale directory never acts on a landing action")
    func staleDirectoryDoesNotLand() async throws {
        let host = CloudTestFixtures.host(id: "host-a", access: "ready")
        let (cloud, fake) = model(landing: .openAuthorized(hostId: "host-a"), hosts: [host])
        fake.directoryFresh = false
        var opened: [String] = []
        cloud.onOpenHost = { opened.append($0) }

        await cloud.applyShellRestore(allowAutoRoute: true)

        #expect(opened.isEmpty, "Core marks a stale directory not fresh; the shell must not land")
    }
}
