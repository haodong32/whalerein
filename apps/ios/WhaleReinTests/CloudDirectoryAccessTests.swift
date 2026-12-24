// Presentation classification for Cloud computers.
//
// Core owns the truth table (`CloudHostAccess::classify`, covered by a
// table-driven Rust test) and projects one typed value per directory row. The
// Swift layer only maps that value exhaustively, so it can no longer drift from
// Central's device-grant rules. This suite pins the mapping and the landing
// decisions that consume it.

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

    @MainActor
    @Test("landingRoute auto-opens or auto-connects a sole online host and shows picker otherwise")
    func landingRouteDecisions() {
        let onlineAuth = host(access: .authorized(online: true))
        let onlineEligible = host(access: .eligible(online: true), enrolled: false, eligible: true)
        let onlineUnavailable = host(access: .unavailable, eligible: false)
        let offlineHost = host(access: .authorized(online: false), online: false)

        #expect(CloudSignInModel.landingRoute(for: [onlineAuth, offlineHost]) == .openAuthorized(onlineAuth))
        #expect(CloudSignInModel.landingRoute(for: [onlineEligible, offlineHost]) == .autoConnect(onlineEligible))
        #expect(CloudSignInModel.landingRoute(for: [onlineAuth, onlineEligible]) == .showPicker)
        #expect(CloudSignInModel.landingRoute(for: [onlineUnavailable]) == .showPicker)
        #expect(CloudSignInModel.landingRoute(for: [offlineHost]) == .showPicker)
        #expect(CloudSignInModel.landingRoute(for: []) == .showPicker)
    }

    @Test("SessionCreateMemory persists per host and clears on sign-out")
    func sessionCreateMemoryRoundTrip() {
        SessionCreateMemory.clearAll()
        SessionCreateMemory.save(hostId: "host-a", agentId: "dsh", cwd: "/tmp/a")
        SessionCreateMemory.save(hostId: "host-b", agentId: "codex", cwd: "/tmp/b")
        #expect(SessionCreateMemory.load(hostId: "host-a") == .init(agentId: "dsh", cwd: "/tmp/a"))
        #expect(SessionCreateMemory.load(hostId: "host-b") == .init(agentId: "codex", cwd: "/tmp/b"))
        SessionCreateMemory.clearAll()
        #expect(SessionCreateMemory.load(hostId: "host-a") == nil)
    }
}
