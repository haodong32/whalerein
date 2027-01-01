// Committed and live message rows with iMessage-minimal send states.

import SwiftUI
import WhaleReinMobile

struct MessageRowView: View {
    /// Width of the recovery column beside the bubble. It scales with Dynamic
    /// Type so an accessibility size cannot break the verb mid-word; at the
    /// default size it is the 58 pt the bubble width was tuned against.
    @ScaledMetric(relativeTo: .caption2) private var statusColumnWidth: CGFloat = 58
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    let bridge: AppStateBridge
    let item: TimelineItem
    let reasoningVisible: Bool
    /// Whether code blocks in this row start wrapped. Threaded from the app
    /// root so the cell never subscribes to `UserDefaults`.
    var wrapCodeLines: Bool = false
    let hostId: String
    let sessionId: String
    var showsTimeDivider: Bool = false
    var isTurnEnd: Bool = false
    var isActiveWorkStep: Bool = false
    var precedingWorkBlocks: [TimelineBlock] = []
    var expandedBlockIds: Set<String>? = nil
    var onToggleExpand: ((String) -> Void)? = nil
    var onInlineLayoutToggle: (() -> Void)? = nil
    /// Seeds the composer with this user message. Only user rows offer the
    /// action, and only when the owning screen supplies the closure.
    var onReuseInComposer: ((String) -> Void)? = nil
    @State private var showsFailure = false
    @State private var showsSelectText = false
    @State private var copyFeedback = CopyFeedback()

    var body: some View {
        VStack(alignment: item.role == .user ? .trailing : .leading, spacing: 5) {
            if showsTimeDivider, let label = MessageTimestampFormatter.dividerLabel(unixMs: item.authoredAtUnixMs) {
                Text(verbatim: label)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 4)
            }
            if item.role == .user {
                withMessageContextMenu(userRow)
            } else {
                assistantBody
            }
            if item.state == .interrupted {
                Text(L10n.conversationInterrupted.key)
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                    .padding(item.role == .user ? .trailing : .leading, 6)
            }
        }
        .frame(
            maxWidth: .infinity,
            maxHeight: .infinity,
            alignment: item.role == .user ? .topTrailing : .topLeading
        )
        .sheet(isPresented: $showsSelectText) {
            NavigationStack {
                ScrollView {
                    Text(verbatim: fullText)
                        .font(.body)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding()
                }
                .navigationTitle(L10n.conversationMessageSelectText.key)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10n.commonDone.key) { showsSelectText = false }
                    }
                }
            }
            .presentationDetents([.medium, .large])
        }
        .confirmationDialog(
            item.state == .failed ? L10n.conversationMessageResend.string : L10n.conversationMessageCheck.string,
            isPresented: $showsFailure,
            titleVisibility: .visible
        ) {
            if isUncertain {
                Button(L10n.conversationMessageCheck.key) {
                    Task { await bridge.recoverCurrentSend(operationId: item.operationId) }
                }
                Button(L10n.conversationMessageResendAnyway.key) {
                    Task { await bridge.resend(itemId: item.itemId, text: fullText) }
                }
            } else {
                Button(L10n.conversationMessageResend.key) {
                    Task { await bridge.resend(itemId: item.itemId, text: fullText) }
                }
                Button(L10n.conversationMessageEdit.key) {
                    bridge.draftText = fullText
                    Task { await bridge.discardLocalItem(item.itemId, restoreToDraft: true) }
                }
                Button(L10n.conversationMessageDelete.key, role: .destructive) {
                    Task { await bridge.discardLocalItem(item.itemId) }
                }
            }
            Button(L10n.commonCancel.key, role: .cancel) {}
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("message.\(item.itemId)")
    }

    /// Display segments for assistant rows: consecutive image attachments merge
    /// into one gallery, everything else keeps its authored position.
    private var displaySegments: [MessageDisplaySegment] {
        MessageDisplaySegments.segments(for: contentBlocks)
    }

    /// Attachments in a user bubble, segmented like assistant rows: committed
    /// raster images become inline images/galleries, files stay cards, and
    /// optimistic local attachments stay on the card path.
    private var userAttachmentSegments: [MessageDisplaySegment] {
        MessageDisplaySegments.userAttachmentSegments(for: contentBlocks)
    }

    private var userRow: some View {
        let attachmentSegments = userAttachmentSegments
        let hasContent = !fullText.isEmpty || !attachmentSegments.isEmpty
        return Group {
            if hasContent || isUncertain || item.state == .failed {
                HStack(alignment: .center, spacing: 2) {
                    Spacer(minLength: 44)
                    if isUncertain {
                        statusButton(
                            symbol: "questionmark.circle.fill",
                            color: .orange,
                            title: L10n.conversationMessageCheck.key
                        )
                    } else if item.state == .failed {
                        statusButton(
                            symbol: "exclamationmark.circle.fill",
                            color: .red,
                            title: L10n.conversationMessageResend.key
                        )
                    }
                    if hasContent {
                        VStack(alignment: .leading, spacing: 8) {
                            if !attachmentSegments.isEmpty {
                                VStack(spacing: 6) {
                                    ForEach(attachmentSegments) { segment in
                                        userAttachmentSegmentView(segment)
                                    }
                                }
                                .padding(.horizontal, 8)
                                .padding(.top, 8)
                                .padding(.bottom, fullText.isEmpty ? 8 : 0)
                            }
                            if !fullText.isEmpty {
                                Text(verbatim: fullText)
                                    .font(.body)
                                    .foregroundStyle(.primary)
                                    .textSelection(.enabled)
                                    .padding(.horizontal, 14)
                                    .padding(.top, attachmentSegments.isEmpty ? 10 : 0)
                                    .padding(.bottom, 10)
                            }
                        }
                        .background(
                            Color(.secondarySystemFill),
                            in: RoundedRectangle(cornerRadius: 20, style: .continuous)
                        )
                        .opacity(item.state == .pending && !isUncertain ? 0.65 : 1)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func userAttachmentSegmentView(_ segment: MessageDisplaySegment) -> some View {
        switch segment {
        case .imageGallery(let payloads):
            InlineImageGalleryView(
                bridge: bridge,
                payloads: payloads,
                hostId: hostId,
                sessionId: sessionId
            )
        case .attachment(let block):
            if let attachment = InlineImageAttachment(block.payload) {
                InlineImageAttachmentView(
                    bridge: bridge,
                    attachment: attachment,
                    hostId: hostId,
                    sessionId: sessionId
                )
            } else {
                userAttachmentView(block)
            }
        case .block(let block):
            userAttachmentView(block)
        }
    }

    @ViewBuilder
    private func userAttachmentView(_ block: TimelineBlock) -> some View {
        if case .attachment(
            let mediaType,
            let name,
            let size,
            let available,
            let reference,
            let cacheKey,
            _,
            _,
            let localPath
        ) = block.payload {
            if reference.isEmpty {
                optimisticAttachmentView(
                    mediaType: mediaType,
                    name: name,
                    size: size,
                    localPath: localPath
                )
            } else {
                AttachmentBlockView(
                    bridge: bridge,
                    mediaType: mediaType,
                    name: name,
                    size: size,
                    available: available,
                    attachmentRef: reference,
                    cacheKey: cacheKey,
                    localPath: localPath,
                    hostId: hostId,
                    sessionId: sessionId,
                    embeddedInBubble: true
                )
            }
        }
    }

    private func optimisticAttachmentView(
        mediaType: String,
        name: String,
        size: UInt64,
        localPath: String?
    ) -> some View {
        let isImage = AttachmentCardPresentation.isImage(mediaType: mediaType)
        return HStack(spacing: 10) {
            if isImage, let localPath, !localPath.isEmpty {
                AttachmentThumbnail(url: URL(fileURLWithPath: localPath))
            } else {
                Image(systemName: optimisticAttachmentSymbol(mediaType: mediaType, name: name))
                    .font(.title3)
                    .foregroundStyle(.secondary)
                    .frame(width: 36, height: 36)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: AttachmentCardPresentation.displayName(name))
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if size > 0 {
                    Text(verbatim: ByteCountFormatter.string(
                        fromByteCount: Int64(size),
                        countStyle: .file
                    ))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 6)
            if item.state == .pending && !isUncertain {
                ProgressView()
                    .controlSize(.mini)
            }
        }
        .padding(10)
        .background(
            Color(.tertiarySystemBackground),
            in: RoundedRectangle(cornerRadius: 12, style: .continuous)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Color(.separator).opacity(0.25), lineWidth: 0.5)
        }
    }

    private func optimisticAttachmentSymbol(mediaType: String, name: String) -> String {
        if mediaType == "inode/directory" { return "folder" }
        if AttachmentCardPresentation.isImage(mediaType: mediaType) { return "photo" }
        if AttachmentCardPresentation.isText(name: name, mediaType: mediaType) {
            return URL(fileURLWithPath: name).pathExtension.lowercased() == "md"
                ? "text.document"
                : "chevron.left.forwardslash.chevron.right"
        }
        if mediaType.contains("pdf") { return "doc.richtext" }
        return "doc"
    }

    /// A failed or uncertain outgoing message shows the icon *and* the verb its
    /// tap performs. A bare red glyph does not tell a reader whether the message
    /// was sent, is pending, or failed, so the recovery affordance has to name
    /// itself; the assistant path states its failure in words already.
    private func statusButton(
        symbol: String,
        color: Color,
        title: LocalizedStringKey
    ) -> some View {
        Button {
            showsFailure = true
        } label: {
            VStack(spacing: 2) {
                Image(systemName: symbol)
                    .font(.body)
                // At accessibility sizes the verb cannot fit beside the bubble
                // without breaking mid-word and squeezing the message, so the
                // glyph (already accessibility-labelled with the verb) stands
                // alone and the bubble keeps its width.
                if !dynamicTypeSize.isAccessibilitySize {
                    Text(title)
                        .font(.caption2.weight(.medium))
                        .lineLimit(2)
                        .multilineTextAlignment(.center)
                        .minimumScaleFactor(0.75)
                }
            }
            .foregroundStyle(color)
            .frame(width: dynamicTypeSize.isAccessibilitySize ? nil : statusColumnWidth)
            .frame(minHeight: 32)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(isUncertain
            ? L10n.conversationMessageCheck.key
            : L10n.conversationMessageResend.key))
    }

    private var isUncertain: Bool {
        item.state == .uncertain
    }

    private var fullText: String {
        item.blocks.compactMap { block -> String? in
            if case .text(let text) = block.payload { return text }
            return nil
        }.joined(separator: "\n")
    }

    private var workSteps: [WorkStep] {
        WorkStepProjection.steps(
            itemId: item.itemId,
            precedingWork: precedingWorkBlocks,
            blocks: item.blocks,
            reasoningVisible: reasoningVisible
        )
    }

    private var contentBlocks: [TimelineBlock] {
        item.blocks.filter {
            switch $0.payload {
            case .reasoning, .tool: false
            default: true
            }
        }
    }

    private var assistantBody: some View {
        let durationText = isTurnEnd ? MessageTimestampFormatter.durationLabel(durationMs: item.turnDurationMs) : nil
        let steps = workSteps
        return VStack(alignment: .leading, spacing: 8) {
            if !steps.isEmpty {
                if isActiveWorkStep {
                    ActiveWorkStepRows(
                        steps: steps,
                        bridge: bridge,
                        hostId: hostId,
                        sessionId: sessionId,
                        expandedBlockIds: expandedBlockIds,
                        onToggleExpand: onToggleExpand
                    )
                } else {
                    TurnWorkDisclosure(
                        itemId: item.itemId,
                        bridge: bridge,
                        hostId: hostId,
                        sessionId: sessionId,
                        steps: steps,
                        durationText: durationText,
                        expandedBlockIds: expandedBlockIds,
                        onToggleExpand: onToggleExpand
                    )
                }
            } else if let durationText {
                Text(verbatim: String(format: L10n.conversationWorkingWorkedFor.string, durationText))
                    .font(.caption.weight(.medium).monospacedDigit())
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 2)
            }
            if !contentBlocks.isEmpty {
                withMessageContextMenu(
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(displaySegments) { segment in
                            segmentView(segment)
                        }
                    }
                )
            }
            if isTurnEnd {
                turnCompletionFooter
            }
        }
        .frame(maxWidth: .infinity, alignment: .topLeading)
    }

    @ViewBuilder
    private func withMessageContextMenu<V: View>(_ content: V) -> some View {
        if fullText.isEmpty {
            content
        } else {
            content.contextMenu {
                Button(L10n.conversationMessageCopy.key) { PlatformPasteboard.setString(fullText) }
                if item.role == .user, let onReuseInComposer {
                    Button {
                        onReuseInComposer(fullText)
                    } label: {
                        Label(L10n.conversationMessageReuse.key, systemImage: "arrow.uturn.left")
                    }
                }
                Button { showsSelectText = true } label: {
                    Label(L10n.conversationMessageSelectText.key, systemImage: "text.cursor")
                }
                ShareLink(item: fullText) {
                    Label(L10n.conversationMessageShare.key, systemImage: "square.and.arrow.up")
                }
            } preview: {
                ScrollView {
                    Text(verbatim: fullText)
                        .font(.body)
                        .foregroundStyle(.primary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                }
                .frame(idealWidth: 320, maxWidth: 340, maxHeight: 360)
                .background(Color(.secondarySystemGroupedBackground))
            }
        }
    }

    private var turnCompletionFooter: some View {
        HStack(spacing: 10) {
            if let time = MessageTimestampFormatter.timeOnly(unixMs: item.authoredAtUnixMs) {
                Text(verbatim: time)
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            if !fullText.isEmpty {
                Button {
                    PlatformPasteboard.setString(fullText)
                    copyFeedback.markCopied()
                } label: {
                    Image(systemName: copyFeedback.isCopied ? "checkmark" : "doc.on.doc")
                        .font(.caption2)
                        .foregroundStyle(copyFeedback.isCopied ? Color.green : Color.secondary)
                        .frame(width: 20, height: 20)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(L10n.conversationMessageCopy.key)
            }
            Spacer(minLength: 0)
        }
        .padding(.top, 2)
        .accessibilityIdentifier("message.turnFooter")
    }

    @ViewBuilder
    private func segmentView(_ segment: MessageDisplaySegment) -> some View {
        switch segment {
        case .block(let block):
            blockView(block)
        case .attachment(let block):
            if let attachment = InlineImageAttachment(block.payload) {
                InlineImageAttachmentView(
                    bridge: bridge,
                    attachment: attachment,
                    hostId: hostId,
                    sessionId: sessionId
                )
            }
        case .imageGallery(let payloads):
            InlineImageGalleryView(
                bridge: bridge,
                payloads: payloads,
                hostId: hostId,
                sessionId: sessionId
            )
        }
    }

    @ViewBuilder
    private func blockView(_ block: TimelineBlock) -> some View {
        switch block.payload {
        case .text(let text):
            MarkdownView(
                text: text,
                messageId: item.itemId,
                defaultWrapCodeLines: wrapCodeLines,
                onInlineLayoutToggle: onInlineLayoutToggle,
                // A workspace reference in the body cannot be opened by the
                // client; the tap copies it and flashes this row's copy
                // confirmation instead of silently doing nothing.
                onPathCopied: { _ in copyFeedback.markCopied() }
            )
        case .notice(let category, let state, let summary, let count):
            if let text = L10nKey.noticeText(category: category, state: state, summary: summary, count: count) {
                let isFailure = L10nKey.isFailureNotice(category: category, state: state)
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    if isFailure {
                        Image(systemName: "exclamationmark.circle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }
                    Text(verbatim: text)
                        .font(.footnote)
                        .foregroundStyle(isFailure ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        case .attachment(
            let mediaType,
            let name,
            let size,
            let available,
            let reference,
            let cacheKey,
            _,
            _,
            let localPath
        ):
            AttachmentBlockView(
                bridge: bridge,
                mediaType: mediaType,
                name: name,
                size: size,
                available: available,
                attachmentRef: reference,
                cacheKey: cacheKey,
                localPath: localPath,
                hostId: hostId,
                sessionId: sessionId
            )
        case .reasoning, .tool:
            EmptyView()
        }
    }
}

private enum MessageTimestampFormatter {
    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .none
        f.timeStyle = .short
        return f
    }()

    private static let monthDayTimeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .short
        f.timeStyle = .short
        return f
    }()

    static func timeOnly(unixMs: Int64) -> String? {
        guard unixMs > 0 else { return nil }
        return timeFormatter.string(from: Date(timeIntervalSince1970: Double(unixMs) / 1000.0))
    }

    static func durationLabel(durationMs: UInt64?) -> String? {
        guard let durationMs, durationMs > 0 else { return nil }
        let totalSeconds = max(1, Int((durationMs + 500) / 1000))
        if totalSeconds < 60 {
            return "\(totalSeconds)s"
        }
        let hours = totalSeconds / 3600
        let minutes = (totalSeconds % 3600) / 60
        let seconds = totalSeconds % 60
        if hours > 0 {
            return minutes == 0 ? "\(hours)h" : "\(hours)h \(minutes)m"
        }
        return seconds == 0 ? "\(minutes)m" : "\(minutes)m \(seconds)s"
    }

    static func dividerLabel(unixMs: Int64) -> String? {
        guard unixMs > 0 else { return nil }
        let date = Date(timeIntervalSince1970: Double(unixMs) / 1000.0)
        if Calendar.current.isDateInToday(date) {
            return timeFormatter.string(from: date)
        }
        return monthDayTimeFormatter.string(from: date)
    }
}
