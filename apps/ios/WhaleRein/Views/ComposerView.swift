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

    private var conversation: ConversationSnapshot? { bridge.conversation }
    private var running: Bool { bridge.isConversationRunning }
    private var hasText: Bool {
        !bridge.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
    private var isOffline: Bool {
        guard let availability = conversation?.availability else { return true }
        return availability != .live
    }
    private var runningDelivery: AppDeliveryChoice {
        let choices = conversation?.delivery.choices ?? [.queue]
        if choices.contains(defaultRunningDelivery) { return defaultRunningDelivery }
        return conversation?.delivery.defaultChoice ?? choices.first ?? .queue
    }
    private var canAct: Bool {
        if running { return !isOffline && hasText }
        return conversation?.composer.canSend == true && !isOffline && hasText
    }

    var body: some View {
        VStack(spacing: 6) {
            if let errorKey = bridge.conversationActionError {
                Label(errorKey.key, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("composer.error")
            }
            PendingInputSlotView(bridge: bridge)
            if !(conversation?.queue?.items.isEmpty ?? true) {
                PendingQueueStrip(bridge: bridge)
            }
            ComposerOptionsBar(bridge: bridge) { showsOptions = true }
            inputRow
        }
        .sheet(isPresented: $showsOptions) {
            ComposerOptionsView(bridge: bridge, hostId: hostId, sessionId: sessionId)
        }
        .task(id: "\(hostId)/\(sessionId)") {
            await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
        }
        .padding(.horizontal, 12)
        .padding(.top, 4)
        .padding(.bottom, 8)
        .sensoryFeedback(.success, trigger: feedback)
    }

    private var inputRow: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField(
                isOffline ? L10n.conversationOfflinePlaceholder.string : L10n.conversationDraftPlaceholder.string,
                text: Binding(
                    get: { bridge.draftText },
                    set: {
                        bridge.draftText = $0
                        bridge.saveDraftDebounced()
                    }
                ),
                axis: .vertical
            )
            .lineLimit(1...6)
            .focused($focused)
            .textFieldStyle(.plain)
            .padding(.horizontal, 14)
            .padding(.vertical, 9)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 20))
            .accessibilityIdentifier("composer.input")

            actionButton
        }
    }

    @ViewBuilder
    private var actionButton: some View {
        if running && !hasText {
            Button {
                feedback += 1
                Task { await bridge.interruptTurn() }
            } label: {
                Image(systemName: "stop.circle.fill")
                    .font(.title2)
                    .foregroundStyle(.red)
            }
            .accessibilityLabel(L10n.conversationStop.key)
            .accessibilityIdentifier("composer.stop")
        } else {
            Button {
                feedback += 1
                Task { await bridge.send(delivery: running ? runningDelivery : .send) }
            } label: {
                Image(systemName: buttonSymbol)
                    .font(.title2)
                    .foregroundStyle(buttonTint)
            }
            .disabled(!canAct)
            .accessibilityLabel(buttonLabel.key)
            .accessibilityIdentifier("composer.send")
            .contextMenu {
                if running && hasText {
                    let alternate: AppDeliveryChoice = runningDelivery == .steer ? .queue : .steer
                    Button(alternate == .steer ? L10n.conversationSteerNow.key : L10n.conversationAddQueue.key) {
                        Task { await bridge.send(delivery: alternate) }
                    }
                }
            }
        }
    }

    private var buttonSymbol: String {
        guard running else { return "arrow.up.circle.fill" }
        return runningDelivery == .steer ? "arrowshape.turn.up.right.circle.fill" : "text.badge.plus"
    }

    private var buttonTint: Color {
        guard canAct else { return Color.secondary }
        return running && runningDelivery == .steer ? .orange : .accentColor
    }

    private var buttonLabel: L10nKey {
        guard running else { return .conversationSend }
        return runningDelivery == .steer ? .conversationSteerNow : .conversationAddQueue
    }
}