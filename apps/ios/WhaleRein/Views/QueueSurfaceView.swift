// Source queue surface backed directly by Core's QueueView snapshot.

import SwiftUI
import WhaleReinMobile

struct QueueSurfaceView: View {
    let bridge: AppStateBridge

    @State private var editingItem: QueueItemView?
    @State private var editText = ""

    private var items: [QueueItemView] { bridge.conversation?.queue?.items ?? [] }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(items) { item in
                HStack(spacing: 8) {
                    Text(verbatim: item.text)
                        .font(.caption)
                        .lineLimit(2)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if item.actions.contains(.promote) {
                        Button {
                            Task { await bridge.performQueueAction(itemId: item.itemId, action: .promote) }
                        } label: {
                            Image(systemName: "arrow.up.circle")
                        }
                        .accessibilityIdentifier("queue.promote.\(item.itemId)")
                    }
                    if item.actions.contains(.edit) {
                        Button {
                            editingItem = item
                            editText = item.text
                        } label: {
                            Image(systemName: "pencil")
                        }
                        .accessibilityIdentifier("queue.edit.\(item.itemId)")
                    }
                    if item.actions.contains(.remove) {
                        Button(role: .destructive) {
                            Task { await bridge.performQueueAction(itemId: item.itemId, action: .remove) }
                        } label: {
                            Image(systemName: "trash")
                        }
                        .accessibilityIdentifier("queue.remove.\(item.itemId)")
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 8))
                .accessibilityIdentifier("queue.item.\(item.itemId)")
            }
        }
        .sheet(item: $editingItem) { item in
            NavigationStack {
                Form {
                    TextEditor(text: $editText)
                        .frame(minHeight: 120)
                }
                .navigationTitle(L10nKey.queueEdit.string)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(L10n.commonCancel.key) { editingItem = nil }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button(L10nKey.queueSaveEdit.key) {
                            let updated = editText
                            editingItem = nil
                            Task {
                                await bridge.performQueueAction(
                                    itemId: item.itemId,
                                    action: .edit,
                                    text: updated
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}
