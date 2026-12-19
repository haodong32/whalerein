// Diagnostics redaction identifiers map to localized words, with a documented
// raw-token fallback for identifiers a newer Core may add.

import Testing
@testable import WhaleRein

@Suite("Diagnostics redaction labels")
struct DiagnosticsRedactionTests {
    @Test("known Core redaction identifiers are localized")
    func knownTokensAreLocalized() {
        let tokens = [
            "message content",
            "tool arguments",
            "draft text",
            "private keys",
            "device tokens",
            "pairing tokens",
            "full ciphertext",
            "host and device ids",
            "workspace, authority, and Agent identities",
            "directory names and local host identities",
        ]
        for token in tokens {
            let localized = DiagnosticsRedaction.label(for: token)
            #expect(localized != token)
            #expect(!localized.isEmpty)
        }
    }

    @Test("an unknown redaction identifier stays visible verbatim")
    func unknownTokenFallsBack() {
        #expect(DiagnosticsRedaction.label(for: "future redaction") == "future redaction")
        #expect(DiagnosticsRedaction.labels(for: ["private keys", "future"]) == [
            L10n.diagnosticsRedactionPrivateKeys.string,
            "future",
        ])
    }
}
