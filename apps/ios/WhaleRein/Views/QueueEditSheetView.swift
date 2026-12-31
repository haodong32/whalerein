// Focused edit sheet for modifying a queued prompt item.

import SwiftUI

struct QueueEditSheet: View {
    @Binding var text: String
    var isSaving: Bool = false
    var errorKey: L10nKey? = nil
    var autoFocus: Bool = true
    let onCancel: () -> Void
    let onSave: (String) -> Void
    @FocusState private var isFocused: Bool

    private var trimmed: String {
        text.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        NavigationStack {
            Form {
                if let errorKey {
                    Section {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }
                }
                TextField(L10n.conversationDraftPlaceholder.key, text: $text, axis: .vertical)
                    .lineLimit(3...8)
                    .focused($isFocused)
                    .disabled(isSaving)
            }
            .navigationTitle(L10nKey.queueEdit.key)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonCancel.key, action: onCancel)
                        .disabled(isSaving)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if isSaving {
                        ProgressView()
                    } else {
                        Button(L10nKey.queueSaveEdit.key) {
                            guard !trimmed.isEmpty else { return }
                            onSave(trimmed)
                        }
                        .disabled(trimmed.isEmpty)
                    }
                }
            }
            .onAppear {
                if autoFocus { isFocused = true }
            }
        }
    }
}
