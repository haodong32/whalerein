// Single-bar composer with one dynamic action and an optional queue strip.

import SwiftUI
import WhaleReinMobile

struct ComposerView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    var isCached: Bool = false
    let defaultRunningDelivery: AppDeliveryChoice
    @FocusState.Binding var focused: Bool

    @State private var showsOptions = false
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
    private var showsOfflinePlaceholder: Bool { isOffline }
    private var isOnlineSynced: Bool {
        conversation?.status == .ready
            && conversation?.history.cached == false
            && conversation?.availability == .live
    }
    private var runningDelivery: AppDeliveryChoice {
        let choices = conversation?.delivery.choices ?? [.queue]
        if choices.contains(defaultRunningDelivery) { return defaultRunningDelivery }
        return conversation?.delivery.defaultChoice ?? choices.first ?? .queue
    }
    private var idleDelivery: AppDeliveryChoice {
        let choices = conversation?.delivery.choices ?? [.send]
        if choices.contains(.send) { return .send }
        return conversation?.delivery.defaultChoice ?? choices.first ?? .queue
    }
    private var canAct: Bool {
        guard !bridge.isSending, !isOffline, hasText else { return false }
        return conversation?.composer.canSend == true
    }
    private var canStop: Bool {
        running && conversation?.composer.canInterrupt == true && !isOffline
    }
    private var isInterrupting: Bool {
        conversation?.composer.interrupting == true
    }

    var body: some View {
        VStack(spacing: 6) {
            if conversation != nil, let errorKey = bridge.conversationActionError {
                HStack(spacing: 6) {
                    Label(errorKey.key, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.red)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Button {
                        bridge.conversationActionError = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10n.commonClose.key)
                }
                .accessibilityIdentifier("composer.error")
            }
            if conversation != nil {
                PendingInputSlotView(bridge: bridge)
            }
            if !(conversation?.queue?.items.isEmpty ?? true) {
                PendingQueueStrip(bridge: bridge)
            }
            ComposerOptionsBar(bridge: bridge, hostId: hostId, sessionId: sessionId) { showsOptions = true }
            inputRow
        }
        .sheet(isPresented: $showsOptions) {
            ComposerOptionsView(bridge: bridge, hostId: hostId, sessionId: sessionId)
                .privacyShieldFromEnvironment()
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

    private var inputRow: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField(
                showsOfflinePlaceholder
                    ? L10n.conversationOfflinePlaceholder.string
                    : L10n.conversationDraftPlaceholder.string,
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
                axis: .vertical
            )
            .lineLimit(1...6)
            .focused($focused)
            .textFieldStyle(.plain)
            .padding(.leading, 14)
            .padding(.vertical, 9)
            .accessibilityIdentifier("composer.input")

            actionButton
                .padding(.trailing, 5)
                .padding(.bottom, 5)
        }
        .frame(minHeight: 44)
        .liquidGlass(in: RoundedRectangle(cornerRadius: 22, style: .continuous))
    }

    @ViewBuilder
    private var actionButton: some View {
        HStack(spacing: 6) {
            if canStop {
                Button {
                    feedback += 1
                    Task { await bridge.interruptTurn() }
                } label: {
                    Group {
                        if isInterrupting {
                            ProgressView()
                                .controlSize(.mini)
                                .tint(.white)
                        } else {
                            Image(systemName: "stop.fill")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(.white)
                        }
                    }
                    .frame(width: 34, height: 34)
                    .background(isInterrupting ? Color.red.opacity(0.6) : Color.red, in: Circle())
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
                    Image(systemName: buttonSymbol)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(canAct ? .white : Color(.tertiaryLabel))
                        .frame(width: 34, height: 34)
                        .background(buttonBackground, in: Circle())
                        .contentShape(Circle())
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
        return runningDelivery == .steer ? "arrowshape.turn.up.right.fill" : "text.badge.plus"
    }

    private var buttonBackground: Color {
        guard canAct else { return Color(.quaternarySystemFill) }
        return running && runningDelivery == .steer ? .orange : .accentColor
    }

    private var buttonLabel: L10nKey {
        guard running else { return .conversationSend }
        return runningDelivery == .steer ? .conversationSteerNow : .conversationAddQueue
    }
}