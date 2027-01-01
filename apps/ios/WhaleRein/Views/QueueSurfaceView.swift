// Collapsible pending-queue strip above the composer with inline steer,
// tap-to-edit text, overflow menu for secondary/destructive actions, and a
// focused edit sheet.

import SwiftUI
import WhaleReinMobile

struct PendingQueueStrip: View {
    let bridge: AppStateBridge
    var onToggleExpanded: (() -> Void)? = nil
    var onEdit: ((QueueItemView) -> Void)? = nil
    @State private var expanded: Bool
    @State private var editingItem: QueueItemView?
    @State private var editingText = ""
    @State private var savingItemId: String?

    init(
        bridge: AppStateBridge,
        initialExpanded: Bool = false,
        onToggleExpanded: (() -> Void)? = nil,
        onEdit: ((QueueItemView) -> Void)? = nil
    ) {
        self.bridge = bridge
        self.onToggleExpanded = onToggleExpanded
        self.onEdit = onEdit
        _expanded = State(initialValue: initialExpanded)
    }

    private var items: [QueueItemView] { bridge.conversation?.queue?.items ?? [] }
    private var sessionKey: String {
        bridge.conversation?.session.map { "\($0.hostId)/\($0.sessionId)" } ?? ""
    }
    private var title: String {
        String(format: L10n.conversationQueueTitle.string, Int64(items.count))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                if let onToggleExpanded {
                    onToggleExpanded()
                } else {
                    withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "text.line.first.and.arrowtriangle.forward")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                        .accessibilityHidden(true)
                    Text(verbatim: title)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.primary)
                    if !expanded, let preview = items.first?.text, !preview.isEmpty {
                        Text(verbatim: preview)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    Image(systemName: expanded ? "chevron.down" : "chevron.up")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                }
                .contentShape(Rectangle())
                .frame(minHeight: 36)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("queue.header")

            if expanded {
                Divider()
                    .padding(.vertical, 2)
                if items.count > 3 {
                    ScrollView {
                        itemList
                    }
                    .frame(maxHeight: 200)
                } else {
                    itemList
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 4)
        .liquidGlass(in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .accessibilityIdentifier("queue.strip")
        .onChange(of: sessionKey) { _, _ in
            expanded = false
            editingItem = nil
            savingItemId = nil
        }
        .onChange(of: items.map(\.itemId)) { _, itemIds in
            if let editing = editingItem, !itemIds.contains(editing.itemId) {
                editingItem = nil
            }
            if let savingId = savingItemId, !itemIds.contains(savingId) {
                savingItemId = nil
            }
        }
        .sheet(item: $editingItem) { item in
            let isSaving = savingItemId == item.itemId
            QueueEditSheet(
                text: $editingText,
                isSaving: isSaving,
                errorKey: bridge.conversationActionError,
                onCancel: {
                    if savingItemId == item.itemId { savingItemId = nil }
                    editingItem = nil
                },
                onSave: { trimmed in
                    guard savingItemId == nil else { return }
                    savingItemId = item.itemId
                    Task {
                        await bridge.performQueueAction(itemId: item.itemId, action: .edit, text: trimmed)
                        if savingItemId == item.itemId { savingItemId = nil }
                        if editingItem?.itemId == item.itemId, bridge.conversationActionError == nil {
                            editingItem = nil
                        }
                    }
                }
            )
            .interactiveDismissDisabled(isSaving)
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
        }
    }

    private var itemList: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                if index > 0 {
                    Divider()
                        .padding(.leading, 22)
                }
                row(item, index: index)
            }
        }
    }

    private func row(_ item: QueueItemView, index: Int) -> some View {
        let canEdit = item.actions.contains(.edit)
        let canRemove = item.actions.contains(.remove)
        return HStack(alignment: .center, spacing: 8) {
            Text(verbatim: "\(index + 1)")
                .font(.caption2.monospacedDigit().weight(.medium))
                .foregroundStyle(.tertiary)
                .frame(width: 14, alignment: .leading)

            if canEdit {
                Button {
                    beginEdit(item)
                } label: {
                    rowText(item.text)
                }
                .buttonStyle(.plain)
            } else {
                rowText(item.text)
            }

            HStack(spacing: 4) {
                if item.actions.contains(.promote) {
                    Button {
                        Task { await bridge.performQueueAction(itemId: item.itemId, action: .promote) }
                    } label: {
                        Image(systemName: "arrow.turn.down.right")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 28, height: 28)
                            .background(Color.accentColor.opacity(0.12), in: Circle())
                            .frame(width: 36, height: 36)
                            .contentShape(Rectangle())
                            .padding(-4)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10n.conversationSteerNow.key)
                    .accessibilityIdentifier("queue.promote.\(item.itemId)")
                }

                if canEdit || canRemove {
                    Menu {
                        if canEdit {
                            Button {
                                beginEdit(item)
                            } label: {
                                Label(L10n.conversationMessageEdit.key, systemImage: "pencil")
                            }
                            .accessibilityIdentifier("queue.edit.\(item.itemId)")
                        }
                        if canRemove {
                            Button(role: .destructive) {
                                Task { await bridge.performQueueAction(itemId: item.itemId, action: .remove) }
                            } label: {
                                Label(L10n.conversationMessageDelete.key, systemImage: "trash")
                            }
                            .accessibilityIdentifier("queue.remove.\(item.itemId)")
                        }
                    } label: {
                        Image(systemName: "ellipsis")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(.secondary)
                            .frame(width: 28, height: 28)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10nKey.queueEdit.key)
                    .accessibilityIdentifier("queue.menu.\(item.itemId)")
                }
            }
        }
        .padding(.vertical, 6)
    }

    private func beginEdit(_ item: QueueItemView) {
        if let onEdit {
            onEdit(item)
        } else {
            editingText = item.text
            editingItem = item
        }
    }

    private func rowText(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.footnote)
            .foregroundStyle(.primary)
            .lineLimit(2)
            .multilineTextAlignment(.leading)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
    }
}

struct PendingQueuePill: View {
    let count: Int
    @Binding var expanded: Bool

    private var title: String {
        String(format: L10n.conversationQueueTitle.string, Int64(count))
    }

    var body: some View {
        Button {
            withAnimation(.snappy(duration: 0.2)) { expanded.toggle() }
        } label: {
            HStack(spacing: 5) {
                Image(systemName: "text.line.first.and.arrowtriangle.forward")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(expanded ? Color.accentColor : Color.secondary)
                    .accessibilityHidden(true)
                Text(verbatim: title)
                    .font(.caption.weight(.medium).monospacedDigit())
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Image(systemName: expanded ? "chevron.down" : "chevron.up")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .liquidGlass(in: Capsule())
            .overlay {
                Capsule()
                    .strokeBorder(Color(.separator).opacity(0.28), lineWidth: 0.5)
            }
        }
        .buttonStyle(.plain)
        .fixedSize(horizontal: true, vertical: false)
        .layoutPriority(1)
        .accessibilityIdentifier("queue.header")
    }
}
