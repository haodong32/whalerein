// Collapsible pending-queue strip above the composer.

import SwiftUI
import WhaleReinMobile

struct PendingQueueStrip: View {
    let bridge: AppStateBridge
    @State private var expanded = false

    private var items: [QueueItemView] { bridge.conversation?.queue?.items ?? [] }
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
                }
                .accessibilityLabel(L10n.conversationSteerNow.key)
                .accessibilityIdentifier("queue.promote.\(item.itemId)")
            }
            if item.actions.contains(.remove) {
                Button {
                    Task {
                        await bridge.performQueueAction(itemId: item.itemId, action: .remove)
                        if bridge.draftText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            bridge.draftText = item.text
                            bridge.saveDraftDebounced()
                        }
                    }
                } label: {
                    Image(systemName: "pencil")
                }
                .accessibilityLabel(L10n.conversationMessageEdit.key)
                .accessibilityIdentifier("queue.edit.\(item.itemId)")
            }
            if item.actions.contains(.remove) {
                Button(role: .destructive) {
                    Task { await bridge.performQueueAction(itemId: item.itemId, action: .remove) }
                } label: {
                    Image(systemName: "trash")
                }
                .accessibilityLabel(L10n.conversationMessageDelete.key)
                .accessibilityIdentifier("queue.remove.\(item.itemId)")
            }
        }
        .buttonStyle(.borderless)
        .padding(.vertical, 2)
    }
}