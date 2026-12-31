// Stop action for the composer bar.
//
// Extracted from `ComposerView` so the composer stays inside the 300-line view
// budget and the hardware-keyboard shortcut lives next to the control it
// mirrors. The button only exists while a turn can be interrupted, so `⌘+.`
// is unavailable exactly when there is nothing to stop.

import SwiftUI

struct ComposerStopButton: View {
    let isInterrupting: Bool
    /// Filled stop glyph when the draft is empty (stop is the primary action).
    let isProminent: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Group {
                if isInterrupting {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(isProminent ? Color(.systemBackground) : Color(.label))
                } else {
                    Image(systemName: "stop.fill")
                        .font(.system(size: 12, weight: .bold))
                        .foregroundStyle(isProminent ? Color(.systemBackground) : Color(.label))
                }
            }
            .frame(width: 34, height: 34)
            .background(isProminent ? Color(.label) : Color(.secondarySystemFill), in: Circle())
            .opacity(isInterrupting ? 0.65 : 1)
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .disabled(isInterrupting)
        // `⌘+.` is Apple's standard stop/cancel shortcut for the running
        // operation. A disabled button never receives the command.
        .keyboardShortcut(".", modifiers: .command)
        .accessibilityLabel(L10n.conversationStop.key)
        .accessibilityIdentifier("composer.stop")
    }
}
