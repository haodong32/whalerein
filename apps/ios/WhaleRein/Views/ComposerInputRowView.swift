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
    @Binding var remoteBrowserSeedsDraftCards: Bool

    @State private var feedback = 0
    @State private var hasClipboardImage = false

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
    private var hasSubmittableContent: Bool {
        hasText || !bridge.composerDraftItems.isEmpty
    }
    private var availabilityPresentation: ConversationAvailabilityPresentation {
        ConversationAvailabilityPresentation.project(
            availability: conversation?.availability,
            agentName: conversation?.agentName,
            error: conversation?.error
        )
    }
    private var isConfirmedOffline: Bool {
        availabilityPresentation.isConfirmedOffline
    }
    private var canAct: Bool {
        guard !bridge.isSending(hostId: hostId, sessionId: sessionId),
              !isConfirmedOffline,
              hasSubmittableContent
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

    private var hasDraftTrayContent: Bool {
        !bridge.composerDraftItems.isEmpty || intake.isStaging
    }

    var body: some View {
        VStack(spacing: 6) {
            completionPopup
            inputRow
        }
        .onAppear { hasClipboardImage = PlatformPasteboard.hasImages }
        .onReceive(NotificationCenter.default.publisher(for: UIPasteboard.changedNotification)) { _ in hasClipboardImage = PlatformPasteboard.hasImages }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didBecomeActiveNotification)) { _ in hasClipboardImage = PlatformPasteboard.hasImages }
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
                status: completion.status,
                items: completion.items,
                offlineMessage: completion.offlineMessage,
                footerActionTitle: completion.footerActionTitle,
                onSelect: { bridge.applyComposerCompletion($0.id) },
                onFooterAction: completion.footerActionTitle == nil ? nil : {
                    bridge.openRemoteBrowserForSession(
                        mode: .multiSelectReference,
                        seedFromDraftCards: false
                    )
                    remoteBrowserSeedsDraftCards = false
                    showsRemoteBrowser = true
                },
                onDismiss: { bridge.dismissComposerCompletion() }
            )
            .transition(.opacity.combined(with: .move(edge: .bottom)))
            .zIndex(6)
        }
    }

    // MARK: - Input pill

    private var inputRow: some View {
        VStack(alignment: .leading, spacing: 0) {
            if hasDraftTrayContent {
                ComposerDraftTrayView(
                    items: bridge.composerDraftItems,
                    isStaging: intake.isStaging,
                    onPreview: { previewingItem = $0 },
                    onRemove: { bridge.removeDraftItem($0) }
                )
                .padding(.horizontal, 8)
                .padding(.top, 8)
                .padding(.bottom, 6)

                Divider()
                    .opacity(0.45)
                    .padding(.horizontal, 12)
            }

            HStack(alignment: .bottom, spacing: 4) {
                ComposerAttachAnchorView(
                    hostName: hostName,
                    isHostOnline: availabilityPresentation.isHostOnlineForPicker,
                    hasClipboardImage: hasClipboardImage,
                    isCameraAvailable: intake.isCameraAvailable,
                    embedded: true,
                    onSelectRemoteFiles: {
                        dismissComposerChrome()
                        bridge.openRemoteBrowserForSession(mode: .multiSelectReference, seedFromDraftCards: true)
                        remoteBrowserSeedsDraftCards = true
                        showsRemoteBrowser = true
                    },
                    onSelectPhotos: {
                        dismissComposerChrome()
                        if bridge.remainingLocalImageQuota > 0 { intake.isShowingPhotos = true } else { intake.failure = .stagingFailed }
                    },
                    onSelectCamera: { dismissComposerChrome(); Task { await intake.requestCamera() } },
                    onSelectLocalFiles: { dismissComposerChrome(); intake.isShowingFiles = true },
                    onPasteClipboardImage: {
                        dismissComposerChrome()
                        if let image = PlatformPasteboard.image { Task { await intake.stagePastedImage(image) } }
                    }
                )
                .padding(.leading, 5)
                .padding(.bottom, 5)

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
                    textInsets: UIEdgeInsets(top: 10, left: 6, bottom: 10, right: 0),
                    highlightedRanges: bridge.composerInlineTokenRanges,
                    accessibilityIdentifier: "composer.input",
                    onSubmit: submit,
                    onEscape: { focused = false },
                    onPasteImage: { image in
                        Task { await intake.stagePastedImage(image) }
                    },
                    onSelectionChange: { text, cursorUTF16 in
                        bridge.updateComposerCursor(text: text, cursorUTF16: cursorUTF16)
                    },
                    pendingCursorUTF16: bridge.pendingDraftCursorUTF16,
                    onConsumeCursor: { bridge.pendingDraftCursorUTF16 = nil }
                )

                actionButton
                    .padding(.trailing, 5)
                    .padding(.bottom, 5)
            }
            .frame(minHeight: 44)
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
                    isProminent: !hasSubmittableContent
                ) {
                    feedback += 1
                    Task { await bridge.interruptTurn() }
                }
            }
            if !canStop || hasSubmittableContent {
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
                    if running && hasSubmittableContent && canAct {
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
    private func dismissComposerChrome() {
        if focused { focused = false }
        if bridge.composerCompletionPresentation != nil {
            bridge.dismissComposerCompletion()
        }
    }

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
