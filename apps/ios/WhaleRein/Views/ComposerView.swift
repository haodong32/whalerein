// Single-bar composer with one dynamic action and an optional queue strip.

import SwiftUI
import WhaleReinMobile

struct ComposerView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    var isCached: Bool = false
    let defaultRunningDelivery: AppDeliveryChoice
    @Binding var focused: Bool

    @State private var showsOptions = false
    @State private var queueExpanded = false
    @State private var feedback = 0

    private var conversation: ConversationSnapshot? {
        guard let current = bridge.conversation,
              current.session?.hostId == hostId,
              current.session?.sessionId == sessionId
        else { return nil }
        return current
    }
    private var running: Bool {
        conversation?.running == true
    }
    private var hasText: Bool {
        !bridge.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    private var isOffline: Bool {
        guard let availability = conversation?.availability else { return false }
        return availability != .live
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
    private var showsOfflinePlaceholder: Bool { isOffline }
    private var isOnlineSynced: Bool {
        conversation?.status == .ready
            && conversation?.history.cached == false
            && conversation?.availability == .live
    }
    private var runningDelivery: AppDeliveryChoice {
        AppStateBridge.resolveRunningDelivery(
            choices: conversation?.delivery.choices ?? [.queue],
            defaultRunningDelivery: defaultRunningDelivery,
            defaultChoice: conversation?.delivery.defaultChoice
        )
    }
    private var idleDelivery: AppDeliveryChoice {
        let choices = conversation?.delivery.choices ?? [.send]
        if choices.contains(.send) { return .send }
        return conversation?.delivery.defaultChoice ?? choices.first ?? .queue
    }
    private var canAct: Bool {
        guard !bridge.isSending(hostId: hostId, sessionId: sessionId), !isOffline, hasText else {
            return false
        }
        return conversation?.composer.canSend == true
    }
    private var canStop: Bool {
        running && conversation?.composer.canInterrupt == true && !isOffline
    }
    private var isInterrupting: Bool {
        conversation?.composer.interrupting == true
    }

    private var showsOptionsBar: Bool {
        if conversation?.composer.canSelectModel == true { return true }
        guard let mgmt = bridge.sessionManagement,
              mgmt.session?.hostId == hostId,
              mgmt.session?.sessionId == sessionId
        else { return false }
        return mgmt.picker?.effective != nil
            || mgmt.effectiveModel != nil
            || mgmt.selection.status == .submitting
            || mgmt.sessionModelStatus == .loading
            || mgmt.catalogStatus == .loading
    }

    private var queueCount: Int {
        conversation?.queue?.items.count ?? 0
    }

    var body: some View {
        VStack(spacing: 6) {
            if conversation != nil {
                PendingInputSlotView(bridge: bridge)
            }
            if queueCount > 0 && queueExpanded {
                PendingQueueStrip(
                    bridge: bridge,
                    initialExpanded: true,
                    onToggleExpanded: {
                        withAnimation(.snappy(duration: 0.2)) { queueExpanded = false }
                    }
                )
            }
            if conversation != nil {
                ComposerStatusBanner(
                    actionError: bridge.conversationActionError,
                    isConfirmedOffline: isConfirmedOffline,
                    isUnavailable: conversation?.availability == .unavailable,
                    offlineLabel: offlineLabel,
                    canReconnect: conversation?.composer.canReconnect == true,
                    onDismissError: { bridge.conversationActionError = nil },
                    onReconnect: { Task { await bridge.reconnectConversation() } }
                )
            }
            if showsOptionsBar || queueCount > 0 {
                HStack(spacing: 8) {
                    if showsOptionsBar {
                        ComposerOptionsBar(bridge: bridge, hostId: hostId, sessionId: sessionId) { showsOptions = true }
                    } else {
                        Spacer(minLength: 0)
                    }
                    if queueCount > 0 {
                        PendingQueuePill(count: queueCount, expanded: $queueExpanded)
                    }
                }
            }
            inputRow
        }
        .onChange(of: queueCount) { _, count in
            if count == 0 { queueExpanded = false }
        }
        .sheet(isPresented: $showsOptions) {
            ComposerOptionsView(
                bridge: bridge,
                hostId: hostId,
                sessionId: sessionId,
                source: .active
            )
        }
        .task(id: "\(hostId)/\(sessionId)/\(isOnlineSynced)") {
            guard isOnlineSynced else { return }
            await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, includeCatalog: false)
        }
        .padding(.horizontal, 16)
        .padding(.top, 6)
        .padding(.bottom, 10)
        .sensoryFeedback(.success, trigger: feedback)
    }

    private var offlineLabel: String {
        guard let conversation else { return L10nKey.conversationConnectionOffline.string }
        switch conversation.availability {
        case .agentOffline:
            let name = conversation.agentName?.trimmingCharacters(in: .whitespacesAndNewlines)
            if let name, !name.isEmpty {
                return "\(name) \(L10nKey.sessionsAgentOffline.string)"
            }
            return L10nKey.conversationOfflineAgent.string
        case .hostOffline:
            return L10nKey.conversationOfflineHost.string
        case .unavailable:
            guard let error = conversation.error else {
                return L10nKey.conversationConnectionTerminal.string
            }
            return L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).string
        default:
            return L10nKey.conversationConnectionOffline.string
        }
    }

    private var inputRow: some View {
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
                placeholder: showsOfflinePlaceholder
                    ? L10n.conversationOfflinePlaceholder.string
                    : L10n.conversationDraftPlaceholder.string,
                isFocused: $focused,
                accessibilityIdentifier: "composer.input"
            )

            actionButton
                .padding(.trailing, 5)
                .padding(.bottom, 5)
        }
        .frame(minHeight: 44)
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
                let stopProminent = !hasText
                Button {
                    feedback += 1
                    Task { await bridge.interruptTurn() }
                } label: {
                    Group {
                        if isInterrupting {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(stopProminent ? Color(.systemBackground) : Color.primary)
                        } else {
                            Image(systemName: "stop.fill")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(stopProminent ? Color(.systemBackground) : Color.primary)
                        }
                    }
                    .frame(width: 34, height: 34)
                    .background(stopProminent ? Color.primary : Color(.tertiarySystemFill), in: Circle())
                    .opacity(isInterrupting ? 0.65 : 1)
                    .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(isInterrupting)
                .accessibilityLabel(L10n.conversationStop.key)
                .accessibilityIdentifier("composer.stop")
            }
            if !canStop || hasText {
                Button {
                    feedback += 1
                    Task { await bridge.send(delivery: running ? runningDelivery : idleDelivery) }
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
