// Collapsible pending-queue strip above the composer with in-place editing.

import SwiftUI
import WhaleReinMobile

struct PendingQueueStrip: View {
    let bridge: AppStateBridge
    @State private var expanded = false
    @State private var editingItem: QueueItemView?
    @State private var editingText = ""

    private var items: [QueueItemView] { bridge.conversation?.queue?.items ?? [] }
    private var sessionKey: String {
        guard let session = bridge.conversation?.session else { return "" }
        return "\(session.hostId)/\(session.sessionId)"
    }
    private var title: String {
        String(format: L10n.conversationQueueTitle.string, Int64(items.count))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Button {
                withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
            } label: {
                HStack(spacing: 7) {
                    Image(systemName: "text.line.first.and.arrowtriangle.forward")
                        .foregroundStyle(.secondary)
                    Text(verbatim: title)
                        .font(.caption.weight(.semibold))
                    Text(verbatim: items.first?.text ?? "")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    Image(systemName: expanded ? "chevron.down" : "chevron.up")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                }
                .contentShape(Rectangle())
                .frame(minHeight: 44)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("queue.header")

            if expanded {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(items) { item in
                        row(item)
                    }
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .liquidGlass(in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .accessibilityIdentifier("queue.strip")
        .onChange(of: sessionKey) { _, _ in
            expanded = false
            editingItem = nil
        }
        .onChange(of: items.map(\.itemId)) { _, itemIds in
            if let editing = editingItem, !itemIds.contains(editing.itemId) {
                editingItem = nil
            }
        }
        .sheet(item: $editingItem) { item in
            NavigationStack {
                Form {
                    TextField(L10n.conversationDraftPlaceholder.key, text: $editingText, axis: .vertical)
                        .lineLimit(2...8)
                }
                .navigationTitle(L10nKey.queueEdit.key)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(L10n.commonCancel.key) { editingItem = nil }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10nKey.queueSaveEdit.key) {
                            let trimmed = editingText.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard !trimmed.isEmpty else { return }
                            editingItem = nil
                            Task {
                                await bridge.performQueueAction(
                                    itemId: item.itemId,
                                    action: .edit,
                                    text: trimmed
                                )
                            }
                        }
                        .disabled(editingText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }
            .presentationDetents([.medium])
            .presentationDragIndicator(.visible)
            .privacyShieldFromEnvironment()
        }
    }

    private func row(_ item: QueueItemView) -> some View {
        HStack(spacing: 6) {
            Text(verbatim: item.text)
                .font(.caption)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)
            if item.actions.contains(.promote) {
                Button {
                    Task { await bridge.performQueueAction(itemId: item.itemId, action: .promote) }
                } label: {
                    Image(systemName: "arrow.up")
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel(L10n.conversationSteerNow.key)
                .accessibilityIdentifier("queue.promote.\(item.itemId)")
            }
            if item.actions.contains(.edit) {
                Button {
                    editingText = item.text
                    editingItem = item
                } label: {
                    Image(systemName: "pencil")
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel(L10n.conversationMessageEdit.key)
                .accessibilityIdentifier("queue.edit.\(item.itemId)")
            }
            if item.actions.contains(.remove) {
                Button(role: .destructive) {
                    Task { await bridge.performQueueAction(itemId: item.itemId, action: .remove) }
                } label: {
                    Image(systemName: "trash")
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel(L10n.conversationMessageDelete.key)
                .accessibilityIdentifier("queue.remove.\(item.itemId)")
            }
        }
        .buttonStyle(.borderless)
        .padding(.vertical, 0)
    }
}
