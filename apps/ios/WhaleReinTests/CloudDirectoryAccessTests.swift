// Presentation classification for Cloud computers: per-device access is
// authoritative, so an enrolled host this device never paired is not openable.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Cloud directory access")
struct CloudDirectoryAccessTests {
    private func host(
        enrolled: Bool,
        eligible: Bool,
        access: String,
        online: Bool = true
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
            deviceAccess: access
        )
    }

    @Test("only a ready device grant opens directly")
    func readyGrantsOpen() {
        #expect(host(enrolled: true, eligible: true, access: "ready").access == .authorized(online: true))
        #expect(host(enrolled: true, eligible: true, access: "granted").access == .authorized(online: true))
    }

    @Test("an enrolled host without a device grant needs connect and preserves online state")
    func absentGrantNeedsConnect() {
        #expect(host(enrolled: true, eligible: true, access: "absent").access == .eligible(online: true))
        #expect(host(enrolled: true, eligible: true, access: "none").access == .eligible(online: true))
        #expect(host(enrolled: false, eligible: true, access: "pending").access == .eligible(online: true))
        #expect(
            host(enrolled: true, eligible: true, access: "absent", online: false).access
                == .eligible(online: false)
        )
    }

    @MainActor
    @Test("a revoked or unavailable device grant cannot be opened")
    func revokedGrantsAreUnavailable() {
        let revokedOnline = host(enrolled: true, eligible: true, access: "revoked", online: true)
        #expect(revokedOnline.access == .unavailable)
        #expect(CloudSignInModel.isHostOnline(revokedOnline) == true)
        #expect(host(enrolled: true, eligible: true, access: "revocation_pending").access == .unavailable)
    }

    @MainActor
    @Test("landingRoute auto-opens or auto-connects a sole online host and shows picker otherwise")
    func landingRouteDecisions() {
        let onlineAuth = host(enrolled: true, eligible: true, access: "ready", online: true)
        let onlineEligible = host(enrolled: false, eligible: true, access: "none", online: true)
        let onlineUnavailable = host(enrolled: true, eligible: false, access: "revoked", online: true)
        let offlineHost = host(enrolled: true, eligible: true, access: "ready", online: false)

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
