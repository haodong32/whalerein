import SwiftUI

extension RootView {
    // MARK: - Root-owned sheets

    /// Session Details sheet. Its content is identity-scoped, so the runtime
    /// clears `presentation.management` when the identity that opened it goes
    /// away (revocation, sign-out, device reset).
    @ViewBuilder
    func ownedDetailsSheet(_ item: ConversationManagement) -> some View {
        if let bridge = app.bridge {
            Group {
                switch item {
                case .details(let hostId, let sessionId):
                    SessionDetailsView(
                        hostId: hostId,
                        sessionId: sessionId,
                        bridge: bridge,
                        cached: app.isCachedConversation(hostId: hostId, sessionId: sessionId)
                    )
                }
            }
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
    }

    /// New-conversation sheet. The Host is captured when the toolbar opens the
    /// sheet; the runtime owned presentation clears it on identity loss.
    @ViewBuilder
    var ownedCreateSheet: some View {
        if let hostId = app.presentation.createHostId ?? createTargetHostId,
           let bridge = app.bridge {
            SessionCreateView(
                hostId: hostId,
                bridge: bridge,
                openConversation: { hostId, sessionId in
                    guard app.isPaired, !app.isAccessBlocked else { return }
                    app.openConversation(hostId: hostId, sessionId: sessionId)
                },
                onRetainedResult: { hostId, sessionId in
                    guard app.isPaired, !app.isAccessBlocked else { return }
                    app.presentNotice(
                        .sessionCreated(hostId: hostId, sessionId: sessionId, title: "")
                    )
                },
                lifecycle: currentCreateLifecycle,
                lifecycleIsCurrent: { lifecycle in
                    createLifecycleIsCurrent(lifecycle)
                }
            )
            .modifier(runtimeContextMarker)
            .privacyShield(app.isPrivacyShieldVisible)
        }
    }

    /// Activation/lifecycle snapshot for a create sheet opened from this root.
    var currentCreateLifecycle: SessionCreateLifecycle {
        SessionCreateLifecycle(
            activationGeneration: app.activationGeneration,
            lifecycleEpoch: app.lifecycleEpoch
        )
    }

    /// A create completion may navigate or surface a notice only while the
    /// activation is unchanged and the shell is still paired and unblocked.
    func createLifecycleIsCurrent(_ lifecycle: SessionCreateLifecycle) -> Bool {
        app.activationGeneration == lifecycle.activationGeneration
            && app.lifecycleEpoch == lifecycle.lifecycleEpoch
            && app.isPaired
            && !app.isAccessBlocked
            && !app.isRevoked
    }

    func canPresentRootSheet(_ route: AppRoute) -> Bool {
        // Invitation pairing is a Standalone-only surface. This second guard
        // keeps any future route mutation from leaking it into Cloud mode.
        if route == .invitation, runtime.activeInstance?.isStandalone != true {
            return false
        }
        #if ENABLE_DEV_TOOLS
        guard !runtime.router.bootstrapToolsPresented else { return false }
        #endif
        return runtime.router.presented == route
    }

    func updateRootSheet(_ route: AppRoute, presented: Bool) {
        #if ENABLE_DEV_TOOLS
        guard !runtime.router.bootstrapToolsPresented else { return }
        #endif
        if !presented, runtime.router.presented == route {
            if route == .invitation {
                runtime.dismissInvitationSheet()
            } else {
                runtime.router.dismiss()
            }
        }
    }

    func handleModalDismissal() {
        #if ENABLE_DEV_TOOLS
        let opensDeveloperTools = opensDeveloperToolsAfterSettings
        opensDeveloperToolsAfterSettings = false
        if opensDeveloperTools {
            runtime.router.showsDeveloperTools = true
        }
        #endif
    }
}

/// Confirmation raised when a Standalone invitation link arrives while a Cloud
/// instance is active. The sheet is never presented before the user confirms
/// the switch.
struct StandalonePairingPromptModifier: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        // Read the observable flags in the modifier body so alerts appear and
        // disappear with them; the setters own pending-URL and error cleanup.
        let isPromptVisible = runtime.isStandalonePairingPromptVisible
        let switchError = runtime.standaloneSwitchError
        content
            .alert(
                L10nKey.cloudPairingLinkTitle.string,
                isPresented: Binding(
                    get: { isPromptVisible },
                    set: { runtime.setStandalonePairingPromptVisible($0) }
                )
            ) {
                Button(L10n.commonCancel.key, role: .cancel) {
                    runtime.cancelStandalonePairingLink()
                }
                Button(L10n.cloudSwitchAndPair.key) {
                    runtime.confirmStandalonePairingLink()
                }
            } message: {
                Text(L10n.cloudPairingLinkMessage.key)
            }
            .alert(
                L10nKey.serviceSwitchFailedTitle.string,
                isPresented: Binding(
                    get: { switchError != nil },
                    set: { if !$0 { runtime.standaloneSwitchError = nil } }
                ),
                presenting: switchError
            ) { _ in
                Button(L10n.commonClose.key, role: .cancel) {
                    runtime.standaloneSwitchError = nil
                }
            } message: { error in
                Text(L10nKey.errorKey(for: error).key)
            }
    }
}
