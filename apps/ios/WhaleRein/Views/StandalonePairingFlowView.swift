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
    @State var cameraAuthorization: QRCameraAuthorization
    @Environment(\.scenePhase) private var scenePhase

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
            initialValue: capture?.authorization ?? AVCaptureQRCodeScanner.currentAuthorization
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
                    .fileImporter(
                        isPresented: $isImportingCA,
                        allowedContentTypes: caContentTypes,
                        allowsMultipleSelection: false
                    ) { result in
                        importSelectedCA(result)
                    }
                }
                .task {
                    model.viewAppeared(hasClipboardStrings: hasClipboardStrings())
                }
                .onChange(of: scenePhase) { _, phase in
                    guard phase == .active else { return }
                    refreshCameraAuthorization()
                }
        }
    }

    @ViewBuilder
    private var content: some View {
        if model.isCompleted {
            ProgressView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityIdentifier("standalone.completed")
        } else if let prompt = model.prompt {
            PairingConfirmationView(
                prompt: prompt,
                preflight: model.preflight,
                isConfirming: model.isConfirming,
                errorKey: model.errorKey,
                queuedLinkKey: model.queuedLinkKey,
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
                StandalonePairingLinkEntryView(
                    model: model,
                    cameraAuthorization: cameraAuthorization
                )
            }

            // Over the live camera, show only one compact dark-glass action
            // (clipboard quick-use or Paste link) — never a two-button strip.
            if isLiveCamera {
                VStack(spacing: 12) {
                    StandalonePairingNoticesView(model: model)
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
                errorKey: model.errorKey,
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

    /// Re-probe the camera when the app returns from Settings. "Open Settings"
    /// only helps if a granted permission upgrades the inline link form to the
    /// live scanner, and a revoked permission falls back to that form instead
    /// of leaving a dead viewfinder.
    private func refreshCameraAuthorization() {
        let current = capture?.authorization ?? AVCaptureQRCodeScanner.currentAuthorization
        if cameraAuthorization != current {
            cameraAuthorization = current
        }
    }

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
        switch CertificatePEMFile.read(result) {
        case .pem(let pem):
            Task { await model.importCA(pem: pem) }
        case .invalid:
            model.reportCAImportFailure()
        case .cancelled:
            break
        }
    }
}
