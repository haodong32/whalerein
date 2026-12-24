// Fingerprint confirmation step for pairing.
//
// The page renders the Core `InvitationPreflight` facts (canonical server
// origin, plaintext/local-network flags) together with the confirmed Host
// fingerprint from the Core pairing prompt. It reads one immutable projection
// slice and sends three intents; it never drives a pairing state machine. The
// insecure-HTTP warning is text + icon, never colour alone.

import SwiftUI
import WhaleReinMobile

struct PairingConfirmationView: View {
    /// Confirmed Host prompt from `ShellSnapshot.pairing`.
    let prompt: PairingPrompt
    /// Side-effect-free invitation facts from Core. `nil` when the caller has
    /// only the post-handshake prompt and no preflight result.
    var preflight: InvitationPreflight? = nil
    /// The approval is in flight and the Host is committing.
    var isConfirming: Bool = false
    /// Flow-level validation feedback.
    var errorKey: L10nKey? = nil
    /// Flow-level queued link: a link that arrived while this page was shown.
    var queuedLinkKey: L10nKey? = nil
    var onConfirm: () -> Void
    var onDecline: () -> Void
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

                VStack(alignment: .leading, spacing: 14) {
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
                }
                .padding(16)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))

                if let errorKey {
                    Text(errorKey.key)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("pairing.error")
                }

                if let queuedLinkKey {
                    Text(queuedLinkKey.key)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("pairing.linkQueued")
                }

                VStack(spacing: 12) {
                    Button(action: onConfirm) {
                        HStack(spacing: 8) {
                            Spacer()
                            if isConfirming {
                                ProgressView().controlSize(.small)
                            }
                            Text(L10n.pairingConfirm.key)
                                .fontWeight(.semibold)
                                .lineLimit(1)
                            Spacer()
                        }
                    }
                    .glassButtonStyle(prominent: true, controlSize: .large)
                    .disabled(isConfirming)
                    .accessibilityIdentifier("pairing.confirm")

                    if isConfirming {
                        Text(L10nKey.pairingOwnerApproval.key)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                    }

                    if onCancel == nil {
                        Button(role: .destructive, action: onDecline) {
                            Text(L10n.pairingDecline.key)
                                .fontWeight(.medium)
                                .frame(maxWidth: .infinity)
                        }
                        .glassButtonStyle(controlSize: .large)
                        .disabled(isConfirming)
                        .accessibilityIdentifier("pairing.decline")
                    }
                }
            }
            .padding(24)
            .frame(maxWidth: 560, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .navigationTitle("")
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
        StandalonePairingNoticeCard(
            title: .standalonePairingInsecureHttpTitle,
            message: String(format: L10n.standalonePairingInsecureHttpBody.string, origin),
            tone: .warning,
            identifier: "pairing.insecureHttpWarning"
        )
    }

    /// Directory display metadata is advisory decoration. When Access did not
    /// answer, the opaque Host id remains the only identity shown.
    private var promptHostLabel: String {
        let name = prompt.displayName.isEmpty ? prompt.hostId : prompt.displayName
        guard !prompt.osFamily.isEmpty else { return name }
        return "\(name) (\(prompt.osFamily))"
    }

    private var promptFingerprint: String {
        prompt.fingerprintDisplay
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
