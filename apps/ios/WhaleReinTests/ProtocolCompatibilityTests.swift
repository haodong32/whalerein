// Core protocol-incompatibility error classification and Host-qualified
// session accessibility labels.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Protocol compatibility")
@MainActor
struct ProtocolCompatibilityTests {
    @Test("the generated error vocabulary renders compatible protocol copy")
    func protocolIncompatibleErrorCopy() {
        #expect(ErrorCode.protocolIncompatible.errorKey == .errorProtocolIncompatible)
        #expect(ErrorCode.unsupported.errorKey == .errorUnsupportedCapability)
    }

    @Test("generated error codes keep the selection, rate-limit, quota and digest copy")
    func errorSurfaceMappings() {
        #expect(ErrorCode.selectionRequired.errorKey == .errorInvalidInput)
        #expect(ErrorCode.rateLimited.errorKey == .errorQuotaExhausted)
        #expect(ErrorCode.quotaExhausted.errorKey == .errorQuotaExhausted)
        #expect(ErrorCode.approvalDigestMismatch.errorKey == .errorConflict)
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
