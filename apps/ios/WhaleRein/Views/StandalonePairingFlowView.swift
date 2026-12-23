// Standalone pairing container: camera-first scan, clipboard quick action,
// manual-link and self-signed-CA drawers, and the preflight-driven fingerprint
// confirmation. The runtime owns the bridge and activation; this view only
// renders the flow model and sends intents.

import SwiftUI
import UniformTypeIdentifiers
#if canImport(UIKit)
import UIKit
#endif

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
    @State private var cameraAuthorization: QRCameraAuthorization

    @MainActor
    init(
        model: StandalonePairingFlowModel,
        capture: (any QRCodeCapturing)? = nil,
        hasClipboardStrings: @escaping () -> Bool = { PlatformPasteboard.hasStrings },
        onCancel: @escaping () -> Void
    ) {
        self.model = model
        self.capture = capture
        self.hasClipboardStrings = hasClipboardStrings
        self.onCancel = onCancel
        _cameraAuthorization = State(
            initialValue: (capture ?? AVCaptureQRCodeScanner()).authorization
        )
    }

    private var isLiveCamera: Bool {
        cameraAuthorization == .authorized
    }

    var body: some View {
        NavigationStack {
            content
                .navigationTitle(isLiveCamera && model.prompt == nil && !model.isCompleted ? "" : L10n.standalonePairingTitle.string)
                .inlineNavigationTitle()
                .toolbar {
                    if model.prompt == nil && !model.isCompleted {
                        ToolbarItem(placement: .cancellationAction) {
                            Button(action: onCancel) {
                                Label(L10n.standalonePairingBack.key, systemImage: "chevron.left")
                            }
                            .accessibilityIdentifier("standalone.back")
                        }
                        ToolbarItem(placement: .topBarTrailing) {
                            Menu {
                                Button {
                                    model.showDrawer(.ca)
                                } label: {
                                    Label(
                                        L10n.standalonePairingCADrawerTitle.key,
                                        systemImage: model.hasCA ? "checkmark.shield.fill" : "checkmark.shield"
                                    )
                                }
                                .accessibilityIdentifier("standalone.menu.ca")
                            } label: {
                                Image(systemName: model.hasCA ? "checkmark.shield.fill" : "ellipsis.circle")
                            }
                            .accessibilityLabel(Text(L10n.standalonePairingActionCA.key))
                            .accessibilityIdentifier("standalone.actionBar.ca")
                        }
                    }
                }
                .sheet(item: Binding(
                    get: { model.drawer },
                    set: { model.drawer = $0 }
                )) { drawer in
                    NavigationStack {
                        sheetContent(for: drawer)
                            .toolbar {
                                ToolbarItem(placement: .cancellationAction) {
                                    Button(L10n.commonClose.key) {
                                        model.hideDrawer()
                                    }
                                    .accessibilityIdentifier("standalone.drawer.close")
                                }
                            }
                    }
                    .presentationDetents([.medium, .large])
                    .presentationDragIndicator(.visible)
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
            ProgressView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("standalone.completed")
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
        ZStack(alignment: .bottom) {
            if isLiveCamera || cameraAuthorization == .notDetermined {
                QRCodeScannerView(
                    capture: capture,
                    isPaused: model.isBusy || model.prompt != nil || model.isCompleted || model.drawer != nil,
                    onPairingLink: { url in Task { await model.handleOpenURL(url) } },
                    onRequestManualEntry: { model.showDrawer(.link) },
                    onAuthorizationChange: { cameraAuthorization = $0 }
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                directLinkEntryFlow
            }

            // Over the live camera, show only one compact dark-glass action
            // (clipboard quick-use or Paste link) — never a two-button strip.
            if isLiveCamera {
                VStack(spacing: 12) {
                    notices
                    if model.isClipboardPillVisible {
                        StandalonePairingClipboardPill {
                            Task { await model.useClipboard(PlatformPasteboard.string) }
                        }
                    }
                    Button {
                        model.showDrawer(.link)
                    } label: {
                        Label(L10n.standalonePairingActionPaste.key, systemImage: "link")
                            .font(.subheadline.weight(.medium))
                            .padding(.horizontal, 18)
                            .padding(.vertical, 10)
                            .liquidGlass(in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("standalone.actionBar.link")
                }
                .environment(\.colorScheme, .dark)
                .padding(.horizontal, 20)
                .padding(.bottom, 28)
                .frame(maxWidth: 440)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    /// Direct link-entry screen used when the camera is unavailable or denied:
    /// skips the empty fallback card + drawer indirection so the user can paste
    /// and continue in one step.
    private var directLinkEntryFlow: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(L10n.standalonePairingLinkDrawerTitle.key)
                            .font(.title2.bold())
                        Text(
                            (cameraAuthorization == .denied || cameraAuthorization == .restricted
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
                    .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 14, style: .continuous))

                    if model.isClipboardPillVisible {
                        StandalonePairingClipboardPill {
                            Task { await model.useClipboard(PlatformPasteboard.string) }
                        }
                    }

                    notices

                    if cameraAuthorization == .denied || cameraAuthorization == .restricted {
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
            .disabled(model.isBusy || model.invitationText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            .padding(.horizontal, 24)
            .padding(.bottom, 16)
            .frame(maxWidth: 440)
            .accessibilityIdentifier("standalone.continue")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(.systemBackground).ignoresSafeArea())
        .accessibilityIdentifier(
            cameraAuthorization == .denied || cameraAuthorization == .restricted
                ? "standalone.scanner.denied"
                : "standalone.scanner.unavailable"
        )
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

    // MARK: - Sheets

    @ViewBuilder
    private func sheetContent(for drawer: StandalonePairingDrawer) -> some View {
        switch drawer {
        case .link:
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
        case .ca:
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
