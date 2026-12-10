// Composer backed directly by Core's ConversationSnapshot and SessionManagementSnapshot.

import SwiftUI
import WhaleReinMobile

struct ComposerView: View {
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    var isCached: Bool = false
    @FocusState.Binding var focused: Bool

    @State private var showsOptions = false
    @State private var showsAttachments = false

    private var conversation: ConversationSnapshot? { bridge.conversation }
    private var availableDeliveries: [AppDeliveryChoice] { conversation?.delivery.choices ?? [.queue] }

    var body: some View {
        VStack(spacing: 6) {
            if let items = conversation?.queue?.items, !items.isEmpty {
                ScrollView {
                    QueueSurfaceView(bridge: bridge)
                }
                .frame(maxHeight: 160)
            }
            statusLines
            ComposerOptionsBar(bridge: bridge) {
                showsOptions = true
            }
            if conversation?.composer.canSend ?? true {
                messageInput
            } else {
                Label(L10nKey.conversationReadOnly.key, systemImage: "eye")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("composer.readOnly")
            }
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
    }

    @ViewBuilder
    private var statusLines: some View {
        if let errorKey = bridge.conversationActionError {
            Label(errorKey.key, systemImage: "exclamationmark.triangle")
                .font(.caption)
                .foregroundStyle(.red)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("composer.error")
        }
        if isCached {
            Label(L10n.sessionsCached.key, systemImage: "internaldrive")
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("composer.cached")
        }
        if availableDeliveries.count > 1 {
            Picker(L10n.conversationSend.key, selection: Binding(
                get: { bridge.effectiveDelivery },
                set: { bridge.selectedDelivery = $0 }
            )) {
                ForEach(availableDeliveries, id: \.self) { choice in
                    Text(deliveryLabel(choice).key).tag(choice)
                }
            }
            .pickerStyle(.segmented)
            .accessibilityIdentifier("composer.delivery")
        }
    }

    private var messageInput: some View {
        HStack(alignment: .bottom, spacing: 8) {
            Button {
                showsAttachments = true
            } label: {
                Image(systemName: "plus")
                    .font(.body.weight(.semibold))
                    .frame(width: 32, height: 32)
            }
            .accessibilityLabel(Text("composer.attachments"))
            .confirmationDialog(Text("composer.attachments"), isPresented: $showsAttachments) {
                Button(L10n.commonCancel.key, role: .cancel) {}
            } message: {
                Text("composer.attachmentsUnavailable")
            }

            TextField(
                L10n.conversationDraftPlaceholder.key,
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
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 18))
            .accessibilityIdentifier("composer.input")

            if bridge.isConversationRunning, conversation?.composer.canInterrupt == true {
                Button {
                    Task { await bridge.interruptTurn() }
                } label: {
                    Image(systemName: "stop.circle.fill")
                        .font(.title2)
                        .foregroundStyle(.red)
                }
                .accessibilityLabel(L10n.conversationStop.key)
                .accessibilityIdentifier("composer.stop")
            }

            Button {
                Task { await bridge.sendDraft() }
            } label: {
                Image(systemName: "arrow.up.circle.fill")
                    .font(.title2)
            }
            .disabled(!bridge.canSendDraft)
            .accessibilityLabel(L10n.conversationSend.key)
            .accessibilityIdentifier("composer.send")
        }
    }

    private func deliveryLabel(_ choice: AppDeliveryChoice) -> L10nKey {
        switch choice {
        case .send: return .conversationDeliverySend
        case .steer: return .conversationDeliverySteer
        case .queue: return .conversationDeliveryQueue
        }
    }
}
