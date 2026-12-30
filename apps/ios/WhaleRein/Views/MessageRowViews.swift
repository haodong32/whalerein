// Committed and live message rows with iMessage-minimal send states.

import SwiftUI
import WhaleReinMobile

struct MessageRowView: View {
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
                    .foregroundStyle(.tertiary)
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
                    Task { await bridge.resend(text: fullText) }
                }
            } else {
                Button(L10n.conversationMessageResend.key) {
                    Task { await bridge.resend(itemId: item.itemId, text: fullText) }
                }
                Button(L10n.conversationMessageEdit.key) {
                    bridge.draftText = fullText
                    Task { await bridge.discardLocalItem(item.itemId) }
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

    /// Display segments for this row: consecutive image attachments merge into
    /// one gallery, everything else keeps its authored position.
    private var displaySegments: [MessageDisplaySegment] {
        MessageDisplaySegments.segments(for: contentBlocks)
    }

    private var userRow: some View {
        let items = userBubbleItems
        let hasContent = !items.isEmpty
        return Group {
            if hasContent || isUncertain || item.state == .failed {
                HStack(alignment: .center, spacing: 2) {
                    Spacer(minLength: 44)
                    if isUncertain {
                        statusButton(symbol: "questionmark.circle.fill", color: .orange)
                    } else if item.state == .failed {
                        statusButton(symbol: "exclamationmark.circle.fill", color: .red)
                    }
                    if hasContent {
                        VStack(alignment: .trailing, spacing: 6) {
                            ForEach(items) { bubble in
                                userBubble(bubble)
                            }
                        }
                        .opacity(item.state == .pending && !isUncertain ? 0.65 : 1)
                    }
                }
            }
        }
    }

    /// One visual bubble of a user message.
    ///
    /// iMessage-style: text, notices and file cards share one gray bubble,
    /// while images (a single image or a collapsed gallery of consecutive
    /// images) form their own borderless rounded bubble. Authored order is
    /// preserved, so a typed-then-attached message reads text above images.
    private enum UserBubbleItem: Identifiable {
        case content([MessageDisplaySegment])
        case image(MessageDisplaySegment)

        var id: String {
            switch self {
            case .content(let segments):
                return "content:" + segments.map(\.id).joined(separator: "|")
            case .image(let segment):
                return "image:" + segment.id
            }
        }
    }

    private var userBubbleItems: [UserBubbleItem] {
        var items: [UserBubbleItem] = []
        var pendingContent: [MessageDisplaySegment] = []
        func flushContent() {
            guard !pendingContent.isEmpty else { return }
            items.append(.content(pendingContent))
            pendingContent.removeAll(keepingCapacity: true)
        }
        for segment in displaySegments {
            if segment.isImageSegment {
                flushContent()
                items.append(.image(segment))
            } else {
                pendingContent.append(segment)
            }
        }
        flushContent()
        return items
    }

    @ViewBuilder
    private func userBubble(_ bubble: UserBubbleItem) -> some View {
        switch bubble {
        case .content(let segments):
            VStack(alignment: .leading, spacing: 6) {
                ForEach(segments) { userSegmentView($0) }
            }
            .background(userBubbleFill, in: userBubbleShape)
        case .image(let segment):
            if case .imageGallery = segment {
                userSegmentView(
                    segment,
                    imageCornerRadius: Self.userImageBubbleInnerCorner
                )
                .clipShape(userBubbleShape)
            } else {
                userSegmentView(segment)
            }
        }
    }

    /// Inner cell radius for a grouped image bubble; the bubble clip supplies
    /// the outer 20pt radius so consecutive photos read as one collage.
    private static let userImageBubbleInnerCorner: CGFloat = 2

    private var userBubbleFill: Color {
        Color(.secondarySystemFill)
    }

    private var userBubbleShape: RoundedRectangle {
        RoundedRectangle(cornerRadius: 20, style: .continuous)
    }

    @ViewBuilder
    private func userSegmentView(
        _ segment: MessageDisplaySegment,
        imageCornerRadius: CGFloat = InlineImageAttachmentModel.cornerRadius
    ) -> some View {
        switch segment {
        case .block(let block):
            switch block.payload {
            case .text(let text):
                Text(verbatim: text)
                    .font(.body)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
            case .notice(_, _, let summary):
                if let summary, !summary.isEmpty {
                    Text(verbatim: summary)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                }
            default:
                // File cards share the text inset inside the gray bubble.
                blockView(block, embeddedInBubble: true)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 6)
            }
        case .attachment(let block):
            if let attachment = InlineImageAttachment(block.payload) {
                InlineImageAttachmentView(
                    bridge: bridge,
                    attachment: attachment,
                    hostId: hostId,
                    sessionId: sessionId,
                    cornerRadius: imageCornerRadius
                )
            }
        case .imageGallery(let payloads):
            InlineImageGalleryView(
                bridge: bridge,
                payloads: payloads,
                hostId: hostId,
                sessionId: sessionId,
                cornerRadius: imageCornerRadius
            )
        }
    }

    private func statusButton(symbol: String, color: Color) -> some View {
        Button {
            showsFailure = true
        } label: {
            Image(systemName: symbol)
                .font(.body)
                .foregroundStyle(color)
                .frame(minWidth: 32, minHeight: 32)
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
    private func blockView(_ block: TimelineBlock, embeddedInBubble: Bool = false) -> some View {
        switch block.payload {
        case .text(let text):
            MarkdownView(
                text: text,
                messageId: item.itemId,
                defaultWrapCodeLines: wrapCodeLines,
                onInlineLayoutToggle: onInlineLayoutToggle
            )
        case .notice(_, _, let summary):
            if let summary, !summary.isEmpty {
                Text(verbatim: summary)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        case .attachment(
            let mediaType,
            let name,
            let size,
            let available,
            let reference,
            _,
            _,
            _,
            _
        ):
            AttachmentBlockView(
                bridge: bridge,
                mediaType: mediaType,
                name: name,
                size: size,
                available: available,
                attachmentRef: reference,
                hostId: hostId,
                sessionId: sessionId,
                embeddedInBubble: embeddedInBubble
            )
        case .reasoning, .tool:
            EmptyView()
        }
    }
}

private enum MessageTimestampFormatter {
    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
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
