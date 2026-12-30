// Composer input area: the attach anchor, draft tray, unified completion popup
// and the single-line-or-multiline input pill with its send/stop control.
//
// Extracted from `ComposerView` to stay inside the view-size budget. Every value
// here is a Core projection; every control forwards one user intent.

import SwiftUI
import WhaleReinMobile

struct ComposerInputRowView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    @Binding var focused: Bool
    let intake: ComposerAttachmentIntake
    @Binding var previewingItem: ComposerDraftItem?
    @Binding var showsRemoteBrowser: Bool

    @State private var attachExpanded = false
    @State private var feedback = 0

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }

    private var running: Bool { conversation?.running == true }
    private var hasText: Bool {
        !bridge.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    /// Confirmed offline only: the transient reconnect window is a passive
    /// readout in the navigation subtitle, not a composer action.
    private var isConfirmedOffline: Bool {
        switch conversation?.availability {
        case .hostOffline, .agentOffline, .unavailable:
            return true
        default:
            return false
        }
    }
    private var canAct: Bool {
        guard !bridge.isSending(hostId: hostId, sessionId: sessionId),
              !isConfirmedOffline,
              hasText
        else { return false }
        return conversation?.composer.canSend == true
    }
    private var canStop: Bool {
        running && conversation?.composer.canInterrupt == true && !isConfirmedOffline
    }
    private var isInterrupting: Bool {
        conversation?.composer.interrupting == true
    }
    private var runningDelivery: AppDeliveryChoice {
        conversation?.delivery.running ?? .queue
    }
    private var idleDelivery: AppDeliveryChoice {
        conversation?.delivery.idle ?? .send
    }
    private var hostName: String {
        bridge.host(hostId)?.displayName ?? ""
    }

    var body: some View {
        VStack(spacing: 6) {
            completionPopup
            activeSkillChip
            ComposerDraftTrayView(
                items: bridge.composerDraftItems,
                onPreview: { previewingItem = $0 },
                onRemove: { bridge.removeDraftItem($0) }
            )
            inputRow
        }
        .onChange(of: bridge.draftText) { _, text in
            if !text.isEmpty, attachExpanded { attachExpanded = false }
        }
        .task(id: "\(hostId)/\(sessionId)/\(conversation?.availability == .live)") {
            guard conversation?.availability == .live else { return }
            bridge.loadComposerCommands(hostId: hostId, sessionId: sessionId)
        }
        .sensoryFeedback(.success, trigger: feedback)
    }

    // MARK: - Completion popup

    @ViewBuilder
    private var completionPopup: some View {
        if let completion = bridge.composerCompletionPresentation {
            ComposerCompletionPopupView(
                trigger: completion.trigger,
                title: completion.title,
                query: completion.query,
                items: completion.items,
                offlineMessage: completion.offlineMessage,
                footerActionTitle: completion.footerActionTitle,
                onSelect: { bridge.applyComposerCompletion($0.id) },
                onFooterAction: completion.footerActionTitle == nil ? nil : {
                    bridge.openRemoteBrowserForSession(mode: .multiSelectReference)
                    showsRemoteBrowser = true
                },
                onDismiss: { bridge.dismissComposerCompletion() }
            )
            .transition(.opacity.combined(with: .move(edge: .bottom)))
            .zIndex(6)
        }
    }

    @ViewBuilder
    private var activeSkillChip: some View {
        if let skill = bridge.activeDraftSkillName, !skill.isEmpty {
            HStack {
                HStack(spacing: 4) {
                    Text(verbatim: skill)
                        .font(.caption.monospaced().weight(.medium))
                    Button {
                        bridge.clearActiveSkill()
                    } label: {
                        Image(systemName: "xmark").font(.caption2.weight(.bold))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(
                        String(format: L10nKey.composerDraftRemove.string, skill)
                    )
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Color.accentColor.opacity(0.14), in: Capsule())
                Spacer(minLength: 0)
            }
        }
    }

    // MARK: - Input pill

    private var inputRow: some View {
        HStack(alignment: .bottom, spacing: 8) {
            ComposerAttachAnchorView(
                hostName: hostName,
                isHostOnline: !isConfirmedOffline,
                hasClipboardImage: PlatformPasteboard.hasImages,
                isCameraAvailable: intake.isCameraAvailable,
                isExpanded: $attachExpanded,
                onSelectRemoteFiles: {
                    bridge.openRemoteBrowserForSession(mode: .multiSelectReference)
                    showsRemoteBrowser = true
                },
                onSelectPhotos: { intake.isShowingPhotos = true },
                onSelectCamera: {
                    Task { await intake.requestCamera() }
                },
                onSelectLocalFiles: { intake.isShowingFiles = true },
                onPasteClipboardImage: {
                    guard let image = PlatformPasteboard.image else { return }
                    Task { await intake.stagePastedImage(image) }
                }
            )
            .zIndex(5)

            inputPill
        }
        .frame(minHeight: 44)
    }

    private var inputPill: some View {
        HStack(alignment: .bottom, spacing: 8) {
            ComposerTextView(
                text: Binding(
                    get: { bridge.draftText },
                    set: {
                        bridge.draftText = $0
                        if bridge.conversationActionError != nil {
                            bridge.conversationActionError = nil
                        }
                        bridge.saveDraftDebounced()
                    }
                ),
                placeholder: isConfirmedOffline
                    ? L10n.conversationOfflinePlaceholder.string
                    : L10n.conversationDraftPlaceholder.string,
                isFocused: $focused,
                accessibilityIdentifier: "composer.input",
                onSubmit: submit,
                onEscape: { focused = false },
                onPasteImage: { image in
                    Task { await intake.stagePastedImage(image) }
                },
                onSelectionChange: { text, cursorUTF16 in
                    bridge.updateComposerCursor(text: text, cursorUTF16: cursorUTF16)
                }
            )

            actionButton
                .padding(.trailing, 5)
                .padding(.bottom, 5)
        }
        .background {
            // Covers the remaining non-text area inside the pill (spacing before
            // the action button, empty vertical space above the button on
            // multiline drafts, and outer button margins) without competing with
            // `ComposerTextView` or enabled action button gestures.
            Color.clear
                .contentShape(RoundedRectangle(cornerRadius: 22, style: .continuous))
                .onTapGesture {
                    if !focused { focused = true }
                }
        }
        .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
    }

    @ViewBuilder
    private var actionButton: some View {
        HStack(spacing: 6) {
            if canStop {
                ComposerStopButton(
                    isInterrupting: isInterrupting,
                    isProminent: !hasText
                ) {
                    feedback += 1
                    Task { await bridge.interruptTurn() }
                }
            }
            if !canStop || hasText {
                Button {
                    submit()
                } label: {
                    if running {
                        HStack(spacing: 4) {
                            Image(systemName: buttonSymbol).font(.system(size: 12, weight: .bold))
                            Text(runningDelivery == .steer ? L10n.conversationDeliverySteer.key : L10n.conversationDeliveryQueue.key)
                                .font(.subheadline.weight(.semibold))
                                .lineLimit(1)
                        }
                        .foregroundStyle(canAct ? .white : Color(.tertiaryLabel))
                        .padding(.horizontal, 12)
                        .frame(height: 34)
                        .background(buttonBackground, in: Capsule())
                        .contentShape(Capsule())
                    } else {
                        Image(systemName: buttonSymbol)
                            .font(.system(size: 15, weight: .semibold))
                            .foregroundStyle(canAct ? .white : Color(.tertiaryLabel))
                            .frame(width: 34, height: 34)
                            .background(buttonBackground, in: Circle())
                            .contentShape(Circle())
                    }
                }
                .buttonStyle(.plain)
                .disabled(!canAct)
                .accessibilityLabel(buttonLabel.key)
                .accessibilityIdentifier("composer.send")
                .contextMenu {
                    if running && hasText && canAct {
                        let alternate: AppDeliveryChoice = runningDelivery == .steer ? .queue : .steer
                        if conversation?.delivery.choices.contains(alternate) == true {
                            Button(alternate == .steer ? L10n.conversationSteerNow.key : L10n.conversationAddQueue.key) {
                                Task { await bridge.send(delivery: alternate) }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Single submit path shared by the send button and the `⌘+Return`
    /// hardware-keyboard shortcut. Silent no-op when the composer cannot act.
    private func submit() {
        guard canAct else { return }
        feedback += 1
        Task { await bridge.send(delivery: running ? runningDelivery : idleDelivery) }
    }

    private var buttonSymbol: String {
        guard running else { return "arrow.up" }
        return runningDelivery == .steer ? "arrow.turn.down.right" : "arrow.up"
    }

    private var buttonBackground: Color {
        canAct ? .accentColor : Color(.quaternarySystemFill)
    }

    private var buttonLabel: L10nKey {
        guard running else { return .conversationSend }
        return runningDelivery == .steer ? .conversationSteerNow : .conversationAddQueue
    }
}
