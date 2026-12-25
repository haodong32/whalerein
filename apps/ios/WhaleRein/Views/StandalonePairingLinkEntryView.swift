// Direct link-entry fallback and inline failure/warning notices for the
// Standalone pairing flow.
//
// The scanner-first container lives in `StandalonePairingFlowView`; these are
// the two surfaces it composes. Both render `StandalonePairingFlowModel` state
// and forward intents, so the view stays a presentation surface with no
// orchestration of its own.

import SwiftUI
import WhaleReinMobile
#if canImport(UIKit)
import UIKit
#endif

/// Direct link-entry screen used when the camera is unavailable or denied:
/// skips the empty fallback card + drawer indirection so the user can paste
/// and continue in one step.
struct StandalonePairingLinkEntryView: View {
    let model: StandalonePairingFlowModel
    let cameraAuthorization: QRCameraAuthorization

    private var cameraDenied: Bool {
        cameraAuthorization == .denied || cameraAuthorization == .restricted
    }

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(L10n.standalonePairingLinkDrawerTitle.key)
                            .font(.title2.bold())
                        Text(
                            (cameraDenied
                                ? L10n.standalonePairingCameraDeniedBody
                                : L10n.standalonePairingCameraUnavailable).key
                        )
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    }
                    .padding(.top, 8)

                    HStack(spacing: 8) {
                        TextField(
                            L10n.standalonePairingLinkDrawerField.key,
                            text: Binding(
                                get: { model.invitationText },
                                set: { model.updateInvitation($0) }
                            )
                        )
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .submitLabel(.go)
                        .onSubmit { Task { await model.submit() } }
                        .accessibilityIdentifier("standalone.linkField")

                        Button(L10n.invitationPaste.key) {
                            model.updateInvitation(PlatformPasteboard.string ?? "")
                        }
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.tint)
                        .disabled(model.isBusy)
                        .accessibilityIdentifier("standalone.paste")
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                    .background(
                        Color(.secondarySystemBackground),
                        in: RoundedRectangle(cornerRadius: 14, style: .continuous)
                    )

                    if model.isClipboardPillVisible {
                        StandalonePairingClipboardPill {
                            Task { await model.useClipboard(PlatformPasteboard.string) }
                        }
                    }

                    StandalonePairingNoticesView(model: model)

                    if cameraDenied {
                        Button {
                            #if canImport(UIKit)
                            if let url = URL(string: UIApplication.openSettingsURLString) {
                                UIApplication.shared.open(url)
                            }
                            #endif
                        } label: {
                            Label(L10n.standalonePairingOpenSettings.key, systemImage: "camera")
                                .font(.subheadline.weight(.medium))
                                .foregroundStyle(.tint)
                        }
                        .buttonStyle(.plain)
                        .padding(.top, 4)
                        .accessibilityIdentifier("standalone.scanner.denied.primary")
                    }
                }
                .padding(24)
                .frame(maxWidth: 520, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
            .scrollDismissesKeyboard(.interactively)

            Button {
                Task { await model.submit() }
            } label: {
                Text(L10n.standalonePairingContinue.key)
                    .fontWeight(.semibold)
                    .frame(maxWidth: .infinity)
            }
            .glassButtonStyle(prominent: true, controlSize: .large)
            .disabled(!model.canSubmitInvitation)
            .padding(.horizontal, 24)
            .padding(.bottom, 16)
            .frame(maxWidth: 440)
            .accessibilityIdentifier("standalone.continue")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground).ignoresSafeArea())
        .accessibilityIdentifier(
            cameraDenied ? "standalone.scanner.denied" : "standalone.scanner.unavailable"
        )
    }
}

/// Inline failure, warning and queued-link notices shared by the scanner
/// overlay and the direct link-entry fallback.
struct StandalonePairingNoticesView: View {
    let model: StandalonePairingFlowModel

    var body: some View {
        if let failure = model.failureCode {
            if failure == .tlsUntrusted {
                StandalonePairingNoticeCard(
                    title: .standalonePairingTlsUntrustedTitle,
                    message: L10n.errorTlsUntrusted.string,
                    tone: .error,
                    primaryTitle: L10n.standalonePairingImportCA,
                    primaryAction: { model.showDrawer(.ca) },
                    secondaryTitle: L10n.standalonePairingRetry,
                    secondaryAction: { Task { await model.retry() } },
                    identifier: "standalone.tlsUntrusted"
                )
            } else if failure == .serverMismatch, let origin = model.serverMismatchOrigin {
                mismatchCard(origin)
            } else if model.showsLocalNetworkHint {
                StandalonePairingNoticeCard(
                    title: .standalonePairingLocalNetworkTitle,
                    message: L10n.errorLocalNetworkDenied.string,
                    hint: .standalonePairingLocalNetworkHint,
                    identifier: "standalone.localNetwork"
                )
            } else {
                genericFailureCard(model.errorKey ?? failure.errorKey)
            }
        } else if let origin = model.serverMismatchOrigin {
            mismatchCard(origin)
        } else if let flowErrorKey = model.flowErrorKey {
            Label {
                Text(flowErrorKey.key)
            } icon: {
                Image(systemName: "exclamationmark.triangle.fill")
            }
            .font(.footnote)
            .foregroundStyle(.red)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityIdentifier("standalone.flowError")
        } else if let queuedLinkKey = model.queuedLinkKey {
            Label {
                Text(queuedLinkKey.key)
            } icon: {
                Image(systemName: "clock.arrow.circlepath")
            }
            .font(.footnote)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityIdentifier("standalone.linkQueued")
        }
    }

    private func genericFailureCard(_ key: L10nKey) -> some View {
        HStack(spacing: 8) {
            Label {
                Text(key.key)
            } icon: {
                Image(systemName: "exclamationmark.triangle.fill")
            }
            .font(.footnote)
            .foregroundStyle(.red)
            Spacer()
            Button(L10n.standalonePairingRetry.key) {
                Task { await model.retry() }
            }
            .font(.footnote)
            .disabled(model.isBusy)
            .accessibilityIdentifier("standalone.retry")
        }
        .accessibilityIdentifier("standalone.error")
    }

    private func mismatchCard(_ origin: String) -> some View {
        StandalonePairingNoticeCard(
            title: .standalonePairingServerMismatchTitle,
            message: String(format: L10n.standalonePairingServerMismatchBody.string, origin),
            identifier: "standalone.serverMismatch"
        )
    }
}
