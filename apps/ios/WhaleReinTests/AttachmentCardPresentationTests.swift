// Pure presentation rules for attachment cards: unavailable state, retry
// failures, preview naming/markdown mode and accessibility text.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Attachment card presentation")
struct AttachmentCardPresentationTests {
    @Test("unavailable covers missing availability and a missing verified file")
    func unavailableMessage() {
        let unavailable = L10n.conversationAttachmentUnavailable.string
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: false,
            fileExists: true
        ) == unavailable)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            fileExists: false
        ) == unavailable)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            fileExists: true
        ) == nil)
    }

    @Test("a failed retry after cancel keeps its failure message")
    func retryFailureAfterCancel() {
        let generic = L10n.conversationAttachmentFailed.string
        #expect(AttachmentCardPresentation.failureMessage(
            state: .cancelled,
            error: nil,
            localError: false
        ) == nil)
        #expect(AttachmentCardPresentation.failureMessage(
            state: .cancelled,
            error: nil,
            localError: true
        ) == generic)
        #expect(AttachmentCardPresentation.failureMessage(
            state: .failed,
            error: nil,
            localError: false
        ) == generic)
    }

    @Test("empty display names fall back and media type selects Markdown")
    func previewNamingAndMarkdown() {
        #expect(AttachmentCardPresentation.displayName("") == L10n.conversationAttachment.string)
        #expect(AttachmentCardPresentation.displayName("report.pdf") == "report.pdf")
        #expect(AttachmentCardPresentation.isMarkdown(
            name: "",
            mediaType: "text/markdown"
        ))
        #expect(AttachmentCardPresentation.isMarkdown(
            name: "notes.md",
            mediaType: "text/plain"
        ))
        #expect(!AttachmentCardPresentation.isMarkdown(
            name: "",
            mediaType: "text/plain"
        ))
    }

    @Test("downloading exposes state, cancel hint, unavailable hint and progress")
    func accessibilityText() {
        let downloading = L10n.conversationAttachmentDownloading.string
        let cancel = L10n.conversationAttachmentCancel.string
        let unavailable = L10n.conversationAttachmentUnavailable.string
        let label = AttachmentCardPresentation.accessibilityLabel(
            name: "report.pdf",
            failure: nil,
            unavailable: nil,
            isDownloading: true
        )
        #expect(label.contains("report.pdf"))
        #expect(label.contains(downloading))
        #expect(AttachmentCardPresentation.accessibilityHint(
            isDownloading: true,
            unavailable: nil
        ) == cancel)
        #expect(AttachmentCardPresentation.accessibilityHint(
            isDownloading: false,
            unavailable: unavailable
        ) == unavailable)
        #expect(AttachmentCardPresentation.progressValue(received: 1, total: 2) == "50%")
        #expect(AttachmentCardPresentation.progressValue(received: 0, total: 0) == "")
    }
}
