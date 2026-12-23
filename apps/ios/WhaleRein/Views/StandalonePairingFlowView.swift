// Standalone pairing container: camera-first scan, clipboard quick action,
// manual-link and self-signed-CA drawers, and the preflight-driven fingerprint
// confirmation. The runtime owns the bridge and activation; this view only
// renders the flow model and sends intents.

import SwiftUI
import UniformTypeIdentifiers

struct StandalonePairingFlowView: View {
    let model: StandalonePairingFlowModel
    /// Camera seam. The Simulator has no camera, so injecting the capture keeps
    /// the fallback surface deterministic in snapshots and previews.
    var capture: (any QRCodeCapturing)? = nil
    /// Clipboard probe. Checking whether the pasteboard holds anything is
    /// side-effect free; reading the contents stays behind an explicit tap.
    var hasClipboardStrings: () -> Bool = { PlatformPasteboard.hasStrings }
    var onCancel: () -> Void

    @State private var isImportingCA = false
    @State private var showsPEMField = false
    @State private var pemText = ""

    var body: some View {
        NavigationStack {
            content
                .navigationTitle(L10n.standalonePairingTitle.string)
                .inlineNavigationTitle()
                .toolbar {
                    // The fingerprint page renders its own Cancel; the scanner and
                    // its drawers use this Back control.
                    if model.prompt == nil {
                        ToolbarItem(placement: .cancellationAction) {
                            Button(action: onCancel) {
                                Label(L10n.standalonePairingBack.key, systemImage: "chevron.left")
                            }
                            .accessibilityIdentifier("standalone.back")
                        }
                    }
                }
                .fileImporter(
                    isPresented: $isImportingCA,
                    allowedContentTypes: caContentTypes,
                    allowsMultipleSelection: false
                ) { result in
                    importSelectedCA(result)
                }
                .task {
                    model.viewAppeared(hasClipboardStrings: hasClipboardStrings())
                }
        }
    }

    @ViewBuilder
    private var content: some View {
        if model.isCompleted {
            completed
        } else if model.prompt != nil {
            PairingConfirmationView(
                pairing: model.pairing,
                preflight: model.preflight,
                onConfirm: { Task { await model.confirm() } },
                onDecline: { Task { await model.decline() } },
                onCancel: onCancel
            )
        } else {
            scannerFlow
        }
    }

    // MARK: - Scanner

    private var scannerFlow: some View {
        ScrollView {
            VStack(spacing: 14) {
                QRCodeScannerView(
                    capture: capture,
                    onPairingLink: { url in Task { await model.handleOpenURL(url) } },
                    onRequestManualEntry: { model.showDrawer(.link) }
                )
                if model.isClipboardPillVisible {
                    StandalonePairingClipboardPill {
                        Task { await model.useClipboard(PlatformPasteboard.string) }
                    }
                }
                notices
                drawers
            }
            .padding(16)
            .frame(maxWidth: 560)
            .frame(maxWidth: .infinity)
        }
        .scrollDismissesKeyboard(.interactively)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            StandalonePairingActionBar(selected: model.drawer) { model.toggleDrawer($0) }
        }
    }

    // MARK: - Failure and warning notices

    @ViewBuilder
    private var notices: some View {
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
                genericFailureCard(failure)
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
        }
    }

    private func genericFailureCard(_ failure: AppErrorCode) -> some View {
        HStack(spacing: 8) {
            Label {
                Text(L10nKey.errorKey(for: failure).key)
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

    // MARK: - Drawers

    @ViewBuilder
    private var drawers: some View {
        if model.drawer == .link {
            StandalonePairingLinkDrawer(
                text: Binding(
                    get: { model.invitationText },
                    set: { model.updateInvitation($0) }
                ),
                isBusy: model.isBusy,
                onSubmit: { Task { await model.submit() } },
                onPaste: { model.updateInvitation(PlatformPasteboard.string ?? "") },
                onClose: { model.hideDrawer() }
            )
        } else if model.drawer == .ca {
            StandalonePairingCADrawer(
                statusKey: model.caStatusKey,
                hasCA: model.hasCA,
                isWorking: model.isCAWorking,
                showsPEMField: $showsPEMField,
                pemText: $pemText,
                onImportFile: { isImportingCA = true },
                onImportPEM: {
                    let pem = pemText
                    pemText = ""
                    showsPEMField = false
                    Task { await model.importCA(pem: pem) }
                },
                onRemove: { Task { await model.removeCA() } },
                onClose: { model.hideDrawer() }
            )
        }
    }

    // MARK: - Completed

    private var completed: some View {
        VStack(spacing: 14) {
            // A static symbol (not a spinner) keeps the completed page stable in
            // golden snapshots and still reads as "done".
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 40))
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            Text(L10n.standalonePairingCompleted.key)
                .font(.headline)
            Text(L10n.standalonePairingCompletedBody.key)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("standalone.completed")
    }

    // MARK: - Helpers

    private var caContentTypes: [UTType] {
        var types: [UTType] = [.plainText]
        if let pem = UTType(filenameExtension: "pem") { types.insert(pem, at: 0) }
        if let crt = UTType(filenameExtension: "crt") { types.insert(crt, at: 0) }
        if let cer = UTType(filenameExtension: "cer") { types.insert(cer, at: 0) }
        return types
    }

    /// Reads one user-selected PEM with security-scoped access. The certificate
    /// body is never logged or displayed.
    private func importSelectedCA(_ result: Result<[URL], Error>) {
        guard case .success(let urls) = result, let url = urls.first else { return }
        let access = url.startAccessingSecurityScopedResource()
        defer {
            if access { url.stopAccessingSecurityScopedResource() }
        }
        guard let data = try? Data(contentsOf: url),
              let pem = String(data: data, encoding: .utf8) else { return }
        Task { await model.importCA(pem: pem) }
    }
}
