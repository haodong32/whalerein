// Verified attachment row. Core downloads into app-owned staging and verifies
// the bytes; only then can the reader share or export the file.

import SwiftUI
import UniformTypeIdentifiers
import WhaleReinMobile

struct AttachmentBlockView: View {
    let bridge: AppStateBridge?
    let mediaType: String
    let name: String
    let size: UInt64
    let available: Bool
    let attachmentRef: String
    let hostId: String
    let sessionId: String

    @State private var exportDocument: VerifiedAttachmentDocument?
    @State private var isExporting = false
    @State private var localErrorKey: L10nKey?

    private var transfer: AttachmentTransfer? {
        bridge?.attachmentTransfer(for: attachmentRef)
    }

    private var isDownloading: Bool {
        transfer?.state == .queued || transfer?.state == .running
    }

    private var verifiedURL: URL? {
        guard let transfer, transfer.state == .completed, transfer.verified,
              let path = transfer.localPath, !path.isEmpty
        else { return nil }
        return URL(fileURLWithPath: path)
    }

    private var errorKey: L10nKey? {
        localErrorKey ?? AppStateBridge.attachmentErrorKey(for: transfer?.error)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: "paperclip")
                    .foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: name.isEmpty ? L10n.conversationAttachment.string : name)
                        .font(.subheadline.weight(.semibold))
                    if size > 0 {
                        Text(verbatim: ByteCountFormatter.string(
                            fromByteCount: Int64(size),
                            countStyle: .file
                        ))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                statusBadge
            }

            if !available {
                Text(L10n.conversationAttachmentUnavailable.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else if isDownloading {
                if let transfer, transfer.total > 0 {
                    let fraction = min(max(Double(transfer.received) / Double(transfer.total), 0), 1)
                    ProgressView(value: fraction)
                        .accessibilityIdentifier("attachment.progress.\(attachmentRef)")
                        .accessibilityValue(Text("\(Int(fraction * 100))%"))
                } else {
                    ProgressView()
                }
                HStack {
                    Text(L10n.conversationAttachmentDownloading.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button(L10n.conversationAttachmentCancel.key) {
                        bridge?.dispatchIgnoringFailure(.cancelAttachment(attachmentRef: attachmentRef))
                    }
                    .font(.caption)
                    .accessibilityIdentifier("attachment.cancel.\(attachmentRef)")
                }
            } else if let url = verifiedURL {
                HStack(spacing: 12) {
                    ShareLink(item: url) {
                        Label(L10n.conversationAttachmentShare.key, systemImage: "square.and.arrow.up")
                            .font(.caption)
                    }
                    .accessibilityIdentifier("attachment.share.\(attachmentRef)")

                    Button {
                        exportDocument = VerifiedAttachmentDocument(sourceURL: url)
                        isExporting = true
                    } label: {
                        Label(L10n.conversationAttachmentExport.key, systemImage: "folder")
                            .font(.caption)
                    }
                    .accessibilityIdentifier("attachment.export.\(attachmentRef)")
                }
            } else {
                HStack {
                    Button(transfer?.state == .failed || transfer?.state == .cancelled
                        ? L10n.commonRetry.key
                        : L10n.conversationAttachmentDownload.key) {
                        Task { await startDownload(overwrite: false) }
                    }
                    .font(.caption)
                    .glassButtonStyle()
                    .controlSize(.small)
                    .accessibilityIdentifier("attachment.download.\(attachmentRef)")

                    if errorKey == .conversationAttachmentConflict {
                        Button(L10n.conversationAttachmentReplace.key) {
                            Task { await startDownload(overwrite: true) }
                        }
                        .font(.caption)
                        .accessibilityIdentifier("attachment.replace.\(attachmentRef)")
                    }
                }
            }

            if let errorKey, !isDownloading {
                Text(errorKey.key)
                    .font(.footnote)
                    .foregroundStyle(Color.red)
                    .accessibilityIdentifier("attachment.error.\(attachmentRef)")
            }
            if let outcome = transfer?.export {
                Text(Self.exportKey(for: outcome).key)
                    .font(.footnote)
                    .foregroundStyle(outcome == .exported ? Color.secondary : Color.red)
                    .accessibilityIdentifier("attachment.exportOutcome.\(attachmentRef)")
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("attachment.\(attachmentRef)")
        .fileExporter(
            isPresented: $isExporting,
            document: exportDocument,
            contentType: Self.contentType(for: mediaType),
            defaultFilename: transfer?.name ?? name
        ) { result in
            isExporting = false
            exportDocument = nil
            let outcome: AppExportOutcome
            switch result {
            case .success:
                outcome = .exported
            case .failure(let error):
                let nsError = error as NSError
                outcome = (nsError.domain == NSCocoaErrorDomain && nsError.code == NSUserCancelledError)
                    ? .cancelled
                    : .failed
            }
            bridge?.dispatchIgnoringFailure(
                .recordAttachmentExport(attachmentRef: attachmentRef, outcome: outcome)
            )
        }
    }

    private func startDownload(overwrite: Bool) async {
        guard let bridge else {
            localErrorKey = .errorUnsupportedCapability
            return
        }
        localErrorKey = nil
        do {
            let staging = try AppStorageLocations.attachmentStagingDirectory(
                in: bridge.dataDirectory,
                hostId: hostId,
                sessionId: sessionId
            )
            try await bridge.dispatch(.beginAttachmentDownload(
                session: SessionRef(hostId: hostId, sessionId: sessionId),
                attachmentRef: attachmentRef,
                destination: staging.path,
                fileName: name.isEmpty ? nil : name,
                overwrite: overwrite,
                mediaType: mediaType,
                name: name
            ))
            bridge.refresh(.attachments)
        } catch {
            localErrorKey = AppStateBridge.errorKey(for: error)
        }
    }

    @ViewBuilder
    private var statusBadge: some View {
        if verifiedURL != nil {
            Label(L10n.conversationAttachmentVerified.key, systemImage: "checkmark.seal")
                .font(.caption2)
                .foregroundStyle(.green)
                .accessibilityIdentifier("attachment.verified.\(attachmentRef)")
        } else if isDownloading {
            ProgressView()
                .controlSize(.small)
        }
    }

    static func exportKey(for outcome: AppExportOutcome) -> L10nKey {
        switch outcome {
        case .exported: return .conversationAttachmentExported
        case .cancelled: return .conversationAttachmentExportCancelled
        case .failed: return .conversationAttachmentExportFailed
        }
    }

    static func contentType(for mediaType: String) -> UTType {
        UTType(mimeType: mediaType) ?? .data
    }
}

struct VerifiedAttachmentDocument: FileDocument {
    static var readableContentTypes: [UTType] { [.data] }

    let sourceURL: URL

    init(sourceURL: URL) {
        self.sourceURL = sourceURL
    }

    init(configuration: ReadConfiguration) throws {
        throw CocoaError(.fileReadUnsupportedScheme)
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        try FileWrapper(url: sourceURL, options: .immediate)
    }
}
