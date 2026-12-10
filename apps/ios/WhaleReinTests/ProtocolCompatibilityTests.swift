// Host protocol compatibility and Host-qualified session accessibility.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Protocol compatibility")
@MainActor
struct ProtocolCompatibilityTests {
    @Test("major-version parsing accepts the supported line and rejects a newer one")
    func versionParsing() {
        #expect(ProtocolCompatibility.major(of: "1") == 1)
        #expect(ProtocolCompatibility.major(of: "1.4") == 1)
        #expect(ProtocolCompatibility.major(of: "2") == 2)
        #expect(ProtocolCompatibility.major(of: "") == nil)
        #expect(ProtocolCompatibility.major(of: "unknown") == nil)

        #expect(ProtocolCompatibility.isCompatible("1"))
        #expect(ProtocolCompatibility.isCompatible("1.9"))
        #expect(!ProtocolCompatibility.isCompatible("2"))
        #expect(!ProtocolCompatibility.isCompatible(""))
        #expect(!ProtocolCompatibility.isCompatible("0"))
        #expect(!ProtocolCompatibility.isCompatible("unknown"))
        #expect(ProtocolCompatibility.incompatibility(for: "2") == "2")
        #expect(ProtocolCompatibility.incompatibility(for: "") == "0")
        #expect(ProtocolCompatibility.incompatibility(for: "0") == "0")
        #expect(ProtocolCompatibility.isLegacyPeer(""))
        #expect(ProtocolCompatibility.isLegacyPeer("0"))
        #expect(!ProtocolCompatibility.isLegacyPeer("2"))
    }

    @Test("AppStateBridge classifies protocol-incompatible error code")
    func protocolIncompatibleErrorCode() {
        #expect(AppStateBridge.appErrorCode(.protocolIncompatible) == .protocolVersionIncompatible)
        #expect(AppStateBridge.appErrorCode(.unsupported) == .unsupportedCapability)
    }

    @Test("session row accessibility labels include the Host identity")
    func sessionAccessibilityLabelIncludesHost() {
        let label = SessionAccessibility.rowLabel(
            title: "Release checklist",
            status: "Idle",
            activity: "2m ago",
            hostId: "studio-mac",
            isCurrent: true,
            selectedText: "Selected"
        )
        #expect(label.contains("studio-mac"))
        #expect(label.contains("Release checklist"))
    }
}
