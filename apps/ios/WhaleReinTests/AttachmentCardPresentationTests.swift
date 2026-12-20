// Pure presentation rules for attachment cards: unavailable state, retry
// failures, preview naming/markdown mode and accessibility text.

import Foundation
import Testing
import WhaleReinMobile
@testable import WhaleRein

@Suite("Attachment card presentation")
struct AttachmentCardPresentationTests {
    @Test("only neither a usable local copy nor an available source is unavailable")
    func unavailableMessage() {
        let unavailable = L10n.conversationAttachmentUnavailable.string
        // A verified local copy keeps the card usable even when the source
        // block is unavailable.
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: false,
            localVerified: true,
            localFileExists: true
        ) == nil)
        // An available source can supply a missing local copy.
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            localVerified: false,
            localFileExists: false
        ) == nil)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            localVerified: true,
            localFileExists: true
        ) == nil)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: false,
            localVerified: false,
            localFileExists: false
        ) == unavailable)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            localVerified: true,
            localFileExists: false
        ) == nil)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: false,
            localVerified: true,
            localFileExists: false
        ) == unavailable)
        // A file on disk without a verified transfer is not proof of a usable
        // local copy; it cannot stand in for an unavailable source.
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: false,
            localVerified: false,
            localFileExists: true
        ) == unavailable)
        #expect(AttachmentCardPresentation.unavailableMessage(
            available: true,
            localVerified: false,
            localFileExists: true
        ) == nil)
    }

    @Test("a verified local copy opens even when source unavailability; a missing file re-downloads")
    func cardActions() {
        #expect(AttachmentCardPresentation.action(
            isDownloading: true,
            localVerified: true,
            localFileExists: true,
            sourceAvailable: false
        ) == .cancelDownload)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: true,
            localFileExists: true,
            sourceAvailable: false
        ) == .openLocalCopy)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: true,
            localFileExists: false,
            sourceAvailable: true
        ) == .redownloadMissingLocalCopy)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: false,
            localFileExists: false,
            sourceAvailable: true
        ) == .download)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: true,
            localFileExists: false,
            sourceAvailable: false
        ) == nil)
        // An unverified file must not open as a local copy; an available
        // source downloads it, and a missing source leaves the card disabled.
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: false,
            localFileExists: true,
            sourceAvailable: true
        ) == .download)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: false,
            localFileExists: true,
            sourceAvailable: false
        ) == nil)
        #expect(AttachmentCardPresentation.action(
            isDownloading: false,
            localVerified: false,
            localFileExists: false,
            sourceAvailable: false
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
