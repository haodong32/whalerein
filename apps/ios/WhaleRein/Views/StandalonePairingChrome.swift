// Shared chrome for the standalone pairing flow: drawer container, clipboard
// quick action, notice cards and the bottom action bar. Kept out of the flow
// view so that file stays within the view line budget.

import SwiftUI

struct StandalonePairingDrawerCard<Content: View>: View {
    let title: L10nKey
    var onClose: () -> Void
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(title.key)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Button(action: onClose) {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(Text(L10n.standalonePairingCollapse.key))
                .accessibilityIdentifier("standalone.drawer.close")
            }
            content
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 16))
        .accessibilityIdentifier("standalone.drawer")
    }
}

/// Shown only when the pasteboard holds something. Reading the contents on
/// appearance would trigger the iOS paste prompt, so the pill reads on tap.
struct StandalonePairingClipboardPill: View {
    let onUse: () -> Void

    var body: some View {
        Button(action: onUse) {
            HStack(spacing: 8) {
                Image(systemName: "doc.on.clipboard")
                    .foregroundStyle(.secondary)
                Text(L10n.standalonePairingClipboardPill.key)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Spacer()
                Text(L10n.standalonePairingClipboardUse.key)
                    .fontWeight(.medium)
                    .foregroundStyle(.tint)
            }
            .font(.footnote)
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(Color(.secondarySystemBackground), in: Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("standalone.clipboardPill")
    }
}

/// One inline notice with optional actions. Used for the plaintext-HTTP warning,
/// a bound-server mismatch, local-network guidance and terminal pairing errors.
struct StandalonePairingNoticeCard: View {
    enum Tone {
        case warning
        case error
    }

    let title: L10nKey
    let message: String
    var hint: L10nKey? = nil
    var tone: Tone = .warning
    var primaryTitle: L10nKey? = nil
    var primaryAction: (() -> Void)? = nil
    var secondaryTitle: L10nKey? = nil
    var secondaryAction: (() -> Void)? = nil
    var identifier: String

    private var tint: Color { tone == .error ? .red : .orange }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label {
                Text(title.key)
                    .font(.subheadline.weight(.semibold))
            } icon: {
                Image(systemName: "exclamationmark.triangle.fill")
            }
            .foregroundStyle(tint)
            Text(message)
                .font(.footnote)
                .foregroundStyle(.secondary)
            if let hint {
                Text(hint.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("\(identifier).hint")
            }
            if primaryTitle != nil || secondaryTitle != nil {
                HStack(spacing: 10) {
                    if let primaryTitle, let primaryAction {
                        Button(primaryTitle.key, action: primaryAction)
                            .glassButtonStyle(prominent: true)
                            .accessibilityIdentifier("\(identifier).primary")
                    }
                    if let secondaryTitle, let secondaryAction {
                        Button(secondaryTitle.key, action: secondaryAction)
                            .glassButtonStyle()
                            .accessibilityIdentifier("\(identifier).secondary")
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 14))
        .overlay(
            RoundedRectangle(cornerRadius: 14)
                .strokeBorder(tint.opacity(0.45), lineWidth: 1)
        )
        .accessibilityIdentifier(identifier)
    }
}

/// Bottom action bar with the two drawers. Camera stays the primary surface;
/// both entries are visually secondary.
struct StandalonePairingActionBar: View {
    let selected: StandalonePairingDrawer?
    let onToggle: (StandalonePairingDrawer) -> Void

    var body: some View {
        HStack(spacing: 12) {
            barButton(.link, title: L10n.standalonePairingActionPaste, systemImage: "link")
            Divider().frame(height: 20)
            barButton(.ca, title: L10n.standalonePairingActionCA, systemImage: "checkmark.seal")
        }
        .font(.footnote.weight(.medium))
        .frame(maxWidth: .infinity)
        .padding(.vertical, 10)
        .background(.bar)
    }

    private func barButton(
        _ drawer: StandalonePairingDrawer,
        title: L10nKey,
        systemImage: String
    ) -> some View {
        Button {
            onToggle(drawer)
        } label: {
            Label(title.key, systemImage: systemImage)
                .foregroundStyle(selected == drawer ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("standalone.actionBar.\(drawer.rawValue)")
    }
}

/// Manual-link drawer. Camera stays primary; this is a secondary entry for a
/// link copied from the Hub.
struct StandalonePairingLinkDrawer: View {
    @Binding var text: String
    let isBusy: Bool
    let onSubmit: () -> Void
    let onPaste: () -> Void
    let onClose: () -> Void

    var body: some View {
        StandalonePairingDrawerCard(title: .standalonePairingLinkDrawerTitle, onClose: onClose) {
            TextField(L10n.standalonePairingLinkDrawerField.key, text: $text)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .keyboardType(.URL)
                .submitLabel(.go)
                .onSubmit(onSubmit)
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 10))
                .accessibilityIdentifier("standalone.linkField")
            HStack(spacing: 10) {
                Button(L10n.standalonePairingContinue.key, action: onSubmit)
                    .glassButtonStyle(prominent: true)
                    .disabled(isBusy || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityIdentifier("standalone.continue")
                Button(L10n.invitationPaste.key, action: onPaste)
                    .glassButtonStyle()
                    .disabled(isBusy)
                    .accessibilityIdentifier("standalone.paste")
            }
        }
    }
}

/// Self-signed CA drawer. The certificate body is written to the instance by
/// the runtime and never rendered back or logged.
struct StandalonePairingCADrawer: View {
    let statusKey: L10nKey
    let hasCA: Bool
    let isWorking: Bool
    @Binding var showsPEMField: Bool
    @Binding var pemText: String
    let onImportFile: () -> Void
    let onImportPEM: () -> Void
    let onRemove: () -> Void
    let onClose: () -> Void

    var body: some View {
        StandalonePairingDrawerCard(title: .standalonePairingCADrawerTitle, onClose: onClose) {
            Text(statusKey.key)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("standalone.ca.status")
            HStack(spacing: 10) {
                Button(action: onImportFile) {
                    Label(L10n.standalonePairingCAImportFile.key, systemImage: "doc.badge.plus")
                }
                .glassButtonStyle()
                .accessibilityIdentifier("standalone.ca.importFile")
                Button {
                    showsPEMField.toggle()
                } label: {
                    Label(L10n.standalonePairingCAPaste.key, systemImage: "doc.on.doc")
                }
                .glassButtonStyle()
                .accessibilityIdentifier("standalone.ca.paste")
            }
            if showsPEMField {
                TextEditor(text: $pemText)
                    .frame(minHeight: 96)
                    .font(.system(.caption, design: .monospaced))
                    .autocorrectionDisabled()
                    .textInputAutocapitalization(.never)
                    .scrollContentBackground(.hidden)
                    .padding(6)
                    .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 10))
                    .accessibilityIdentifier("standalone.ca.pemField")
                Button(L10n.standalonePairingImportCA.key, action: onImportPEM)
                    .glassButtonStyle(prominent: true)
                    .disabled(isWorking || pemText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityIdentifier("standalone.ca.importPEM")
            }
            if hasCA {
                Button(role: .destructive, action: onRemove) {
                    Label(L10n.standalonePairingCARemove.key, systemImage: "trash")
                }
                .disabled(isWorking)
                .accessibilityIdentifier("standalone.ca.remove")
            }
            Text(L10n.standalonePairingCANote.key)
                .font(.caption2)
                .foregroundStyle(.secondary)
            if isWorking {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(L10n.standalonePairingImportCA.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("standalone.ca.working")
            }
        }
    }
}
