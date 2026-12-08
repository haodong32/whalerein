// Composer with draft persistence, capability-aware delivery picker, Send, Stop
// and explicit pending/uncertain status text.

import SwiftUI

struct ComposerView: View {
    @Environment(\.colorScheme) private var colorScheme
    @Bindable var model: ConversationModel
    var isCached: Bool = false
    var management: SessionManagementModel? = nil
    @State private var showsOptions = false
    @State private var showsAttachments = false
    @FocusState.Binding var focused: Bool

    var body: some View {
        VStack(spacing: 6) {
            if !model.queue.items.isEmpty {
                ScrollView {
                    QueueSurfaceView(model: model)
                }
                .frame(maxHeight: 160)
            }
            sessionStatusLine
            statusLines
            if let management {
                ComposerOptionsBar(management: management) {
                    showsOptions = true
                }
            }
            if model.capabilities?.supportsSending == true {
                messageInput
            } else {
                statusLabel(L10nKey.conversationReadOnly.key, systemImage: "eye", color: .secondary)
                    .accessibilityIdentifier("composer.readOnly")
            }
        }
        .sheet(isPresented: $showsOptions) {
            if let management {
                ComposerOptionsView(management: management, hostId: model.hostId, sessionId: model.sessionId)
            }
        }
        .task(id: "\(model.hostId)/\(model.sessionId)") {
            await management?.loadModel(hostId: model.hostId, sessionId: model.sessionId)
        }
        .padding(.horizontal, 12)
        .padding(.top, 4)
        .padding(.bottom, 8)
    }

    private var messageInput: some View {
        HStack(alignment: .center, spacing: 12) {
            Button {
                showsAttachments = true
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 19, weight: .medium))
                    .foregroundStyle(Color(.label))
                    .frame(width: 38, height: 36)
                    .liquidGlass(in: Capsule())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text("composer.attachments"))
            .confirmationDialog(Text("composer.attachments"), isPresented: $showsAttachments) {
                Button("composer.file") {}.disabled(true)
                Button("composer.photo") {}.disabled(true)
                Button("composer.camera") {}.disabled(true)
            } message: {
                Text("composer.attachmentsUnavailable")
            }

            HStack(spacing: 8) {
                TextField(
                    L10n.conversationDraftPlaceholder.key,
                    text: Binding(
                        get: { model.composerDraft },
                        set: { newValue in
                            model.draft = newValue
                            model.draftChanged()
                        }
                    ),
                    axis: .vertical
                )
                .lineLimit(1...6)
                .focused($focused)
                .frame(maxWidth: .infinity, alignment: .leading)
                .frame(minHeight: 24)
                .accessibilityIdentifier("composer.field")
                .accessibilityLabel(L10n.conversationDraftPlaceholder.key)
                sendButton
            }
            .padding(.leading, 12)
            .padding(.trailing, 6)
            .padding(.vertical, 6)
            .liquidGlass(in: RoundedRectangle(cornerRadius: 18))
        }
        .font(.subheadline)
    }

    /// Session-scoped exceptions only. The authoritative Host connection lives
    /// in the chrome next to the session title, not in the composer.
    private var sessionStatusLine: some View {
        HStack(spacing: 6) {
            if isCached {
                Label(L10n.conversationCached.key, systemImage: "internaldrive")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .labelStyle(.titleAndIcon)
                    .accessibilityIdentifier("conversation.cached")
            }
            if model.isRunning {
                Button(role: .destructive) {
                    Task { await model.stopRun() }
                } label: {
                    Label(L10n.conversationStop.key, systemImage: "stop.circle")
                }
                .font(.caption2.weight(.semibold))
                .disabled(!model.canStop)
                .accessibilityIdentifier("composer.stop")
            }
            if model.watchEnded {
                Text(L10n.conversationWatchEnded.key)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("conversation.watchEnded")
                Button(L10n.conversationReconnect.key) {
                    Task { await model.reconnectWatch() }
                }
                .font(.caption2.weight(.semibold))
                .buttonStyle(.borderless)
                .disabled(model.isReconnecting)
                .accessibilityIdentifier("composer.reconnect")
                .accessibilityLabel(L10n.conversationReconnect.key)
                .accessibilityValue(L10n.conversationWatchEndedHint.key)
            }
            // Keep the reconnect control clear of the floating debug chip,
            // which occupies the trailing edge in fixture builds.
            Spacer(minLength: 0)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var statusLines: some View {
        VStack(alignment: .leading, spacing: 2) {
            if let key = model.stopStatusKey {
                statusLabel(key.key, systemImage: "stop.circle", color: .secondary)
                    .accessibilityIdentifier("conversation.stopStatus")
            }
            if let key = model.draftStorageWarningKey {
                // Non-blocking: the typed text stays usable, but the user is
                // told it may not survive a restart when storage failed.
                statusLabel(key.key, systemImage: "externaldrive.badge.exclamationmark", color: .orange)
                    .accessibilityIdentifier("composer.draftStorageWarning")
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// Status rows combine the icon and the localized text into one element so
    /// the identifier never resolves to an SF Symbol accessibility label such as
    /// "Send" or "Wi-Fi Off".
    private func statusLabel(_ key: LocalizedStringKey, systemImage: String, color: Color) -> some View {
        HStack(spacing: 4) {
            Image(systemName: systemImage)
                .accessibilityHidden(true)
            Text(key)
        }
        .font(.caption)
        .foregroundStyle(color)
        .accessibilityElement(children: .combine)
    }

    private var sendButton: some View {
        Button {
            Task { await model.send() }
        } label: {
            Image(systemName: "arrow.up")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(model.canSend
                    ? (colorScheme == .dark ? Color.black : Color.white)
                    : Color(uiColor: .secondaryLabel))
                .frame(width: 32, height: 26)
                .background(model.canSend ? Color.accentColor : Color.secondary.opacity(0.35), in: Capsule())
        }
        .buttonStyle(.plain)
        .disabled(!model.canSend)
        .accessibilityIdentifier("composer.send")
        .accessibilityLabel(L10n.conversationSend.key)
    }
}
