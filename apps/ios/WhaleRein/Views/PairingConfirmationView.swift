// Fingerprint confirmation step for pairing.
//
// The page renders the Core `InvitationPreflight` facts (canonical server
// origin, plaintext/local-network flags) together with the confirmed Host
// fingerprint from the pairing prompt. The insecure-HTTP warning is text + icon,
// never colour alone.

import SwiftUI
import WhaleReinMobile

struct PairingConfirmationView: View {
    @Bindable var pairing: PairingModel
    /// Side-effect-free invitation facts from Core. `nil` for the legacy
    /// invitation sheet, which only has the post-handshake prompt.
    var preflight: InvitationPreflight? = nil
    /// Flow overrides. When `nil` the page drives the pairing model directly
    /// (the legacy invitation sheet behavior).
    var onConfirm: (() -> Void)? = nil
    var onDecline: (() -> Void)? = nil
    var onCancel: (() -> Void)? = nil

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                Text(L10n.pairingTitle.key)
                    .font(.title2.bold())
                    .accessibilityIdentifier("pairing.title")

                Text(L10n.pairingSubtitle.key)
                    .foregroundStyle(.secondary)

                if let preflight, preflight.isInsecureHttp {
                    insecureHTTPWarning(origin: preflight.accessOrigin)
                }

                VStack(alignment: .leading, spacing: 12) {
                    if let origin = preflight?.accessOrigin {
                        labeledValue(L10n.standalonePairingServerOriginLabel, value: origin)
                            .accessibilityIdentifier("pairing.serverOrigin")
                    }
                    labeledValue(L10n.pairingHostLabel, value: promptHostLabel)
                        .accessibilityIdentifier("pairing.host")
                    VStack(alignment: .leading, spacing: 4) {
                        Text(L10n.pairingFingerprintLabel.key)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text(promptFingerprint)
                            .font(.system(.footnote, design: .monospaced))
                            .textSelection(.enabled)
                            .accessibilityIdentifier("pairing.fingerprint")
                    }
                    if let preflight, preflight.isLocalNetwork {
                        Label(L10n.standalonePairingLocalNetworkHint.key, systemImage: "wifi")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("pairing.localNetwork")
                    }
                }
                .padding(16)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))

                VStack(alignment: .leading, spacing: 8) {
                    Label(L10n.pairingExpiryNote.key, systemImage: "clock")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("pairing.expiryNote")
                    Label(L10n.pairingLostResultNote.key, systemImage: "arrow.uturn.backward")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("pairing.lostResultNote")
                }

                if let errorKey = pairing.errorKey {
                    Text(errorKey.key)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("pairing.error")
                }

                if let queuedKey = pairing.queuedLinkKey {
                    Text(queuedKey.key)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("pairing.linkQueued")
                }

                VStack(spacing: 12) {
                    Button {
                        if let onConfirm {
                            onConfirm()
                        } else {
                            Task { await pairing.confirm() }
                        }
                    } label: {
                        HStack {
                            Spacer()
                            if pairing.isBusy {
                                ProgressView().controlSize(.small)
                            }
                            Text(pairing.isBusy ? L10nKey.pairingOwnerApproval.key : L10n.pairingConfirm.key)
                                .fontWeight(.semibold)
                            Spacer()
                        }
                    }
                    .glassButtonStyle(prominent: true)
                    .controlSize(.large)
                    .disabled(pairing.isBusy)
                    .accessibilityIdentifier("pairing.confirm")

                    Button(role: .destructive) {
                        if let onDecline {
                            onDecline()
                        } else {
                            Task { await pairing.decline() }
                        }
                    } label: {
                        Text(L10n.pairingDecline.key)
                            .frame(maxWidth: .infinity)
                    }
                    .glassButtonStyle()
                    .controlSize(.large)
                    .disabled(pairing.isBusy)
                    .accessibilityIdentifier("pairing.decline")
                }
            }
            .padding(24)
            .frame(maxWidth: 560, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .navigationTitle(L10n.pairingTitle.string)
        .inlineNavigationTitle()
        .toolbar {
            if let onCancel {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonCancel.key, action: onCancel)
                        .accessibilityIdentifier("pairing.cancel")
                }
            }
        }
    }

    /// The warning pairs colour with an icon and explicit text so it survives
    /// colour-blind rendering and the status is never conveyed by colour alone.
    private func insecureHTTPWarning(origin: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Label {
                Text(L10n.standalonePairingInsecureHttpTitle.key)
                    .font(.subheadline.weight(.semibold))
            } icon: {
                Image(systemName: "exclamationmark.triangle.fill")
            }
            .foregroundStyle(.orange)
            Text(String(format: L10n.standalonePairingInsecureHttpBody.string, origin))
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
        .overlay(
            RoundedRectangle(cornerRadius: 12)
                .strokeBorder(Color.orange.opacity(0.5), lineWidth: 1)
        )
        .accessibilityIdentifier("pairing.insecureHttpWarning")
    }

    /// Directory display metadata is advisory decoration. When Access did not
    /// answer, the opaque Host id remains the only identity shown.
    private var promptHostLabel: String {
        guard let prompt = pairing.prompt else { return "" }
        let name = prompt.displayName.isEmpty ? prompt.hostId : prompt.displayName
        guard !prompt.osFamily.isEmpty else { return name }
        return "\(name) (\(prompt.osFamily))"
    }

    private var promptFingerprint: String {
        pairing.prompt?.fingerprintDisplay ?? ""
    }

    private func labeledValue(_ label: L10nKey, value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label.key)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text(verbatim: value)
                .font(.body)
        }
    }
}
