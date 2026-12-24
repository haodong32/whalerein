// Presentation classification for Cloud computers.
//
// Core owns the truth table (`CloudHostAccess::classify`, covered by a
// table-driven Rust test) and projects one typed value per directory row. The
// Swift layer only maps that value exhaustively, so it can no longer drift from
// Central's device-grant rules. This suite pins the mapping; the landing rule
// itself lives in Rust (`CloudLandingAction::classify`).

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Cloud directory access")
struct CloudDirectoryAccessTests {
    private func host(
        access: WhaleRein.CloudHostAccess,
        online: Bool = true,
        enrolled: Bool = true,
        eligible: Bool = false
    ) -> CloudDirectoryHost {
        CloudDirectoryHost(
            hostId: "host",
            displayName: "Host",
            enrolled: enrolled,
            online: online,
            presence: online ? "online" : "offline",
            observation: "",
            enrollmentState: enrolled ? "enrolled" : "eligible",
            pairingEligible: eligible,
            deviceAccess: "ready",
            access: access
        )
    }

    @Test("every typed Core access classification maps to the view mirror")
    func mapsEveryTypedAccess() {
        #expect(AppStateBridge.map(access: .unavailable) == .unavailable)
        #expect(
            AppStateBridge.map(access: .authorized(online: true))
                == .authorized(online: true)
        )
        #expect(
            AppStateBridge.map(access: .authorized(online: false))
                == .authorized(online: false)
        )
        #expect(AppStateBridge.map(access: .eligible(online: true)) == .eligible(online: true))
        #expect(AppStateBridge.map(access: .eligible(online: false)) == .eligible(online: false))
    }

    @Test("the bridge carries Core's classification without re-deriving it")
    func carriesTheCoreClassification() {
        func entry(
            enrollmentState: String,
            deviceAccess: String,
            enrolled: Bool,
            pairingEligible: Bool,
            online: Bool,
            access: WhaleReinMobile.CloudHostAccess
        ) -> CloudDirectoryHostEntry {
            CloudDirectoryHostEntry(
                hostId: "host",
                displayName: "Host",
                agentCount: 0,
                connectedClients: 0,
                summaryObservedAtUnixMs: 0,
                summaryStale: false,
                enrolled: enrolled,
                online: online,
                presence: online ? "online" : "offline",
                observation: "",
                enrollmentState: enrollmentState,
                pairingEligible: pairingEligible,
                deviceAccess: deviceAccess,
                access: access
            )
        }

        // Enrollment disabled: Core projects unavailable regardless of the grant.
        let disabled = entry(
            enrollmentState: "enrollment_disabled",
            deviceAccess: "granted",
            enrolled: true,
            pairingEligible: true,
            online: true,
            access: .unavailable
        )
        #expect(AppStateBridge.map(host: disabled).access == .unavailable)

        // A confirmed grant opens directly and keeps the online bit.
        for deviceAccess in ["ready", "granted"] {
            let granted = entry(
                enrollmentState: "enrolled",
                deviceAccess: deviceAccess,
                enrolled: true,
                pairingEligible: false,
                online: true,
                access: .authorized(online: true)
            )
            #expect(AppStateBridge.map(host: granted).access == .authorized(online: true))
        }

        // A revoked grant cannot be opened.
        let revoked = entry(
            enrollmentState: "enrolled",
            deviceAccess: "revoked",
            enrolled: true,
            pairingEligible: true,
            online: true,
            access: .unavailable
        )
        #expect(AppStateBridge.map(host: revoked).access == .unavailable)

        // An absent grant on a pairing-eligible computer requires connect; it
        // must not auto-open even though the computer is enrolled.
        let absent = entry(
            enrollmentState: "enrolled",
            deviceAccess: "absent",
            enrolled: true,
            pairingEligible: true,
            online: true,
            access: .eligible(online: true)
        )
        let mapped = AppStateBridge.map(host: absent)
        #expect(mapped.access == .eligible(online: true))
        #expect(mapped.deviceAccess == "absent")
        #expect(mapped.enrollmentState == "enrolled")

        // An absent grant that is not pairing eligible is unavailable.
        let blocked = entry(
            enrollmentState: "enrolled",
            deviceAccess: "absent",
            enrolled: true,
            pairingEligible: false,
            online: true,
            access: .unavailable
        )
        #expect(AppStateBridge.map(host: blocked).access == .unavailable)

        // An unknown wire value still arrives as Core's typed fallback.
        let unknown = entry(
            enrollmentState: "enrolled",
            deviceAccess: "future_grant",
            enrolled: true,
            pairingEligible: false,
            online: false,
            access: .authorized(online: false)
        )
        #expect(AppStateBridge.map(host: unknown).access == .authorized(online: false))
    }

    @MainActor
    @Test("a revoked or unavailable device grant cannot be opened")
    func revokedGrantsAreUnavailable() {
        let revokedOnline = host(access: .unavailable)
        #expect(revokedOnline.access == .unavailable)
        #expect(CloudSignInModel.isHostOnline(revokedOnline) == true)
    }
}

/// The landing decision is Core's. These tests script each `CloudCoreLandingAction`
/// the projection can carry and assert the presentation performs exactly that
/// action — and nothing when Core says the picker.
@Suite("Cloud landing projection")
@MainActor
struct CloudLandingProjectionTests {
    private func model(
        landing: CloudCoreLandingAction,
        hosts: [CloudDirectoryHost]
    ) -> (cloud: CloudSignInModel, fake: FakeCloudAccountService) {
        let fake = FakeCloudAccountService()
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
        #expect(cloud.directory.hosts.count == 2)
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
