// Shared chrome for the standalone pairing flow: drawer container, clipboard
// quick action, notice cards and the bottom action bar. Kept out of the flow
// view so that file stays within the view line budget.

import SwiftUI

/// Bottom-anchored modal sheet surface for secondary pairing controls (manual
/// link entry over the live camera, or custom CA import). Uses a dimmed
/// backdrop and flush bottom corners instead of floating over a second row of
/// buttons.
struct StandalonePairingDrawerCard<Content: View>: View {
    let title: L10nKey
    var onClose: () -> Void
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text(title.key)
                    .font(.headline)
                Spacer()
                Button(action: onClose) {
                    Image(systemName: "xmark.circle.fill")
                        .font(.title3)
                        .symbolRenderingMode(.hierarchical)
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(Text(L10n.standalonePairingCollapse.key))
                .accessibilityIdentifier("standalone.drawer.close")
            }
            content
        }
        .padding(.horizontal, 20)
        .padding(.top, 20)
        .padding(.bottom, 28)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color(.systemBackground),
            in: UnevenRoundedRectangle(
                topLeadingRadius: 28,
                bottomLeadingRadius: 0,
                bottomTrailingRadius: 0,
                topTrailingRadius: 28,
                style: .continuous
            )
        )
        .shadow(color: .black.opacity(0.18), radius: 24, y: -4)
        .accessibilityIdentifier("standalone.drawer")
    }
}

/// Compact clipboard suggestion pill. Reading the pasteboard stays behind an
/// explicit tap so iOS never raises an unsolicited paste prompt.
struct StandalonePairingClipboardPill: View {
    let onUse: () -> Void

    var body: some View {
        Button(action: onUse) {
            HStack(spacing: 8) {
                Image(systemName: "doc.on.clipboard")
                Text(L10n.standalonePairingClipboardPill.key)
                    .lineLimit(1)
                Text("·")
                    .foregroundStyle(.secondary)
                Text(L10n.standalonePairingClipboardUse.key)
                    .fontWeight(.semibold)
                    .foregroundStyle(.tint)
            }
            .font(.subheadline)
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .liquidGlass(in: Capsule())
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
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            tint.opacity(0.08),
            in: RoundedRectangle(cornerRadius: 16, style: .continuous)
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
        HStack(spacing: 10) {
            barButton(.link, title: L10n.standalonePairingActionPaste, systemImage: "link")
            barButton(.ca, title: L10n.standalonePairingActionCA, systemImage: "checkmark.seal")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private func barButton(
        _ drawer: StandalonePairingDrawer,
        title: L10nKey,
        systemImage: String
    ) -> some View {
        let isActive = selected == drawer
        return Button {
            onToggle(drawer)
        } label: {
            Label(title.key, systemImage: systemImage)
                .font(.subheadline.weight(isActive ? .semibold : .medium))
                .lineLimit(1)
                .minimumScaleFactor(0.85)
                .frame(maxWidth: .infinity)
                .padding(.horizontal, 14)
                .padding(.vertical, 11)
                .foregroundStyle(isActive ? AnyShapeStyle(.tint) : AnyShapeStyle(.primary))
                .liquidGlass(in: Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("standalone.actionBar.\(drawer.rawValue)")
    }
}

/// Manual-link sheet presented over the live camera when the user chooses to
/// enter a link copied from Desktop Hub.
struct StandalonePairingLinkDrawer: View {
    @Binding var text: String
    let isBusy: Bool
    let onSubmit: () -> Void
    let onPaste: () -> Void
    let onClose: () -> Void

    var body: some View {
        Form {
            Section {
                HStack(spacing: 8) {
                    TextField(L10n.standalonePairingLinkDrawerField.key, text: $text)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .submitLabel(.go)
                        .onSubmit(onSubmit)
                        .accessibilityIdentifier("standalone.linkField")
                    Button(L10n.invitationPaste.key, action: onPaste)
                        .font(.subheadline.weight(.medium))
                        .disabled(isBusy)
                        .accessibilityIdentifier("standalone.paste")
                }
            }
            Section {
                Button(action: onSubmit) {
                    Text(L10n.standalonePairingContinue.key)
                        .fontWeight(.semibold)
                        .frame(maxWidth: .infinity)
                }
                .disabled(isBusy || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .accessibilityIdentifier("standalone.continue")
            }
        }
        .navigationTitle(L10n.standalonePairingLinkDrawerTitle.string)
        .inlineNavigationTitle()
        .accessibilityIdentifier("standalone.drawer")
    }
}

/// Self-signed CA sheet. Uses a native inset-grouped Form so it matches system
/// iOS sheets; the certificate body is written to the instance by the runtime
/// and never rendered back or logged.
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
        Form {
            Section {
                LabeledContent(L10n.standalonePairingActionCA.key) {
                    Text(statusKey.key)
                        .foregroundStyle(hasCA ? .primary : .secondary)
                        .accessibilityIdentifier("standalone.ca.status")
                }
                Button(action: onImportFile) {
                    Label(L10n.standalonePairingCAImportFile.key, systemImage: "doc.badge.plus")
                }
                .disabled(isWorking)
                .accessibilityIdentifier("standalone.ca.importFile")

                Button {
                    showsPEMField.toggle()
                } label: {
                    Label(L10n.standalonePairingCAPaste.key, systemImage: "doc.on.doc")
                }
                .disabled(isWorking)
                .accessibilityIdentifier("standalone.ca.paste")
            } footer: {
                Text(L10n.standalonePairingCANote.key)
            }

            if showsPEMField {
                Section {
                    TextEditor(text: $pemText)
                        .frame(minHeight: 110)
                        .font(.system(.caption, design: .monospaced))
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                        .accessibilityIdentifier("standalone.ca.pemField")
                    Button(action: onImportPEM) {
                        Text(L10n.standalonePairingImportCA.key)
                            .fontWeight(.semibold)
                            .frame(maxWidth: .infinity)
                    }
                    .disabled(isWorking || pemText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityIdentifier("standalone.ca.importPEM")
                }
            }

            if hasCA {
                Section {
                    Button(role: .destructive, action: onRemove) {
                        Label(L10n.standalonePairingCARemove.key, systemImage: "trash")
                    }
                    .disabled(isWorking)
                    .accessibilityIdentifier("standalone.ca.remove")
                }
            }

            if isWorking {
                Section {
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
        .navigationTitle(L10n.standalonePairingCADrawerTitle.string)
        .inlineNavigationTitle()
        .accessibilityIdentifier("standalone.drawer")
    }
}
