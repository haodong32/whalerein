// Core protocol-incompatibility error classification and Host-qualified
// session accessibility labels.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Protocol compatibility")
@MainActor
struct ProtocolCompatibilityTests {
    @Test("AppStateBridge classifies protocol-incompatible error code")
    func protocolIncompatibleErrorCode() {
        #expect(AppStateBridge.appErrorCode(.protocolIncompatible) == .protocolVersionIncompatible)
        #expect(AppStateBridge.appErrorCode(.unsupported) == .unsupportedCapability)
    }

    @Test("AppStateBridge keeps selection, rate-limit, quota, and digest classifications")
    func errorSurfaceMappings() {
        #expect(AppStateBridge.appErrorCode(.selectionRequired) == .invalidInput)
        #expect(AppStateBridge.appErrorCode(.rateLimited) == .quotaExhausted)
        #expect(AppStateBridge.appErrorCode(.quotaExhausted) == .quotaExhausted)
        #expect(AppStateBridge.appErrorCode(.approvalDigestMismatch) == .staleApproval)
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
