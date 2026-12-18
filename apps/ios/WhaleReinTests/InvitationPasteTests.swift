// Tests for invitation paste feedback and the view's error precedence.

import Foundation
import Testing
@testable import WhaleRein

@Suite("Invitation paste feedback")
@MainActor
struct InvitationPasteTests {
    private static func appSourceRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("WhaleRein", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(Self.appSourceRoot(), "app source root not found from #filePath")
        return try String(contentsOf: root.appendingPathComponent(relativePath), encoding: .utf8)
    }

    @Test("typing after an empty paste clears the paste feedback")
    func typingClearsEmptyPasteFeedback() {
        let model = PairingModel(bridge: nil)
        model.paste("")
        #expect(model.queuedLinkKey == .invitationPastedNothing)

        model.updateInvitation("whalerein://pair?invite=abc")

        #expect(model.queuedLinkKey == nil)
    }

    @Test("continuing after an empty paste clears the paste feedback")
    func continuingClearsEmptyPasteFeedback() async {
        let model = PairingModel(bridge: nil)
        model.updateInvitation("not a pairing link")
        model.paste("")
        #expect(model.queuedLinkKey == .invitationPastedNothing)

        await model.submit()

        #expect(model.errorKey != nil)
        #expect(model.queuedLinkKey == nil)
    }

    @Test("InvitationView delegates paste feedback to the pairing model")
    func viewDoesNotShadowModelErrors() throws {
        let view = try source("Views/InvitationView.swift")
        #expect(
            !view.contains("pasteboardError"),
            "the view must not keep local pasteboard error state that can outlive typing or shadow pairing errors"
        )
        #expect(view.contains("pairing.paste("))
        #expect(view.contains("pairing.errorKey"))
    }
}
