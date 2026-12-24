// One-shot notices, settings preferences, sheet dismissal and URL entry
// for the runtime. These are the shell's presentation seams; business
// decisions stay in Core and the runtime's root lifecycle.

import Foundation
import Network
import WhaleReinMobile

/// Owns one orchestration seam for ``AppRuntime``.
///
/// The coordinator is stateless: every field it reads or writes lives on
/// the runtime it receives, so replacing the activation stays a runtime
/// concern and the call graph keeps its activation-generation fences.
@MainActor
final class RuntimePresentationCoordinator {
    unowned let runtime: AppRuntime

    init(runtime: AppRuntime) {
        self.runtime = runtime
    }

    /// Present a result the user must still decide on after the originating
    /// surface is gone. One notice is live at a time; a newer result replaces
    /// the older one.
    func presentNotice(_ notice: AppNotice) {
        self.runtime.notice = notice
    }

    func dismissNotice() {
        runtime.notice = nil
    }

    /// Open the session named by a retained create/fork result, then clear the
    /// notice so it cannot reprompt after the user acted on it.
    func openNoticeSession() {
        guard case let .sessionCreated(hostId, sessionId, title) = runtime.notice else { return }
        runtime.notice = nil
        guard runtime.isPaired, !runtime.isAccessBlocked else { return }
        runtime.openConversation(hostId: hostId, sessionId: sessionId, title: title ?? "")
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> BootstrapError? {
        let previous = runtime.reasoningVisible
        runtime.reasoningVisible = visible
        if let config = runtime.environment.configuration {
            do {
                _ = try config.setReasoningVisible(visible)
            } catch {
                runtime.reasoningVisible = previous
                return (error as? BootstrapError) ?? .configuration
            }
        }
        return nil
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> BootstrapError? {
        let previous = runtime.defaultRunningDelivery
        runtime.defaultRunningDelivery = delivery
        if let config = runtime.environment.configuration {
            do {
                _ = try config.setDefaultRunningDelivery(delivery)
            } catch {
                runtime.defaultRunningDelivery = previous
                return (error as? BootstrapError) ?? .configuration
            }
        }
        runtime.forwardDefaultRunningDelivery()
        return nil
    }

    /// Forward the shell-owned running-delivery preference into Core.
    ///
    /// The shell reads `app.toml`; Core never does. The preference is
    /// instance-level Core state, so every bridge activation re-dispatches it
    /// here (cold start, configuration retry, instance switch and fixture
    /// scenario) exactly as a Settings change does.
    func forwardDefaultRunningDelivery() {
        guard let bridge = runtime.bridge else { return }
        let delivery = runtime.defaultRunningDelivery
        Task { await bridge.setDefaultRunningDelivery(delivery) }
    }

    /// Invitation pairing exists only in Standalone mode. Cloud computers are
    /// authorized by signing in with the same account on the desktop Hub.
    func openManualPairing() {
        guard !runtime.isRevoked else {
            runtime.appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        guard runtime.activeInstance?.isStandalone == true else {
            runtime.appLog.log(.notice, .pairing, "pairing.manualPairingIgnored")
            return
        }
        // An unpaired Standalone instance renders the scanning container as its
        // root; a paired one adds another computer through the same container
        // presented as a sheet.
        if !runtime.isPaired {
            Task { [runtime] in await runtime.openStandalonePairingRoot() }
            return
        }
        runtime.openStandalonePairingFlow()
    }

    func dismissSheet() {
        runtime.router.dismiss()
    }

    /// Dismiss the sheets `RootView` owns. Router routes are dismissed by
    /// `dismissSheet`; this covers presentation whose content carries
    /// identity-scoped session data (details, create) and must not survive the
    /// identity that opened it.
    func dismissOwnedSheets() {
        runtime.presentation.dismissOwnedSheets()
    }

    func handleOpenURL(_ url: URL) async {
        guard !runtime.isRevoked else { return }
        let generation = runtime.activationGeneration
        if CloudSignInModel.isCloudCallback(url) {
            guard generation == runtime.activationGeneration else { return }
            await runtime.cloudSignIn?.receiveCallback(url)
            return
        }
        guard InvitationParser.isPairingRoute(url) else {
            runtime.appLog.log(.notice, .pairing, "pairing.nonPairingLinkIgnored")
            return
        }
        guard generation == runtime.activationGeneration else { return }
        // An open container receives the link on its own pairing model, which
        // queues it while another pairing step is in flight.
        if let session = runtime.standaloneFlowSession {
            runtime.presentation.showsStandalonePairing = true
            await session.model.handleOpenURL(url)
            return
        }
        // An unpaired Standalone instance renders the container as its root; the
        // link goes to that same flow without opening a modal surface.
        if runtime.activeInstance?.isStandalone == true, !runtime.isPaired {
            _ = await runtime.beginStandalonePairingFlow(initialURL: url, presentation: .root)
            return
        }
        // Every other case enters the pairing container. On Cloud the persisted
        // active instance is untouched and the container holds a temporary
        // in-memory Standalone bridge.
        _ = await runtime.beginStandalonePairingFlow(initialURL: url)
    }

    // MARK: - Instance CA & Local configuration
}

@MainActor
extension AppRuntime {
    func presentNotice(_ notice: AppNotice) {
        runtimePresentation.presentNotice(notice)
    }

    func dismissNotice() {
        runtimePresentation.dismissNotice()
    }

    func openNoticeSession() {
        runtimePresentation.openNoticeSession()
    }

    @discardableResult
    func setReasoningVisible(_ visible: Bool) -> BootstrapError? {
        return runtimePresentation.setReasoningVisible(visible)
    }

    @discardableResult
    func setDefaultRunningDelivery(_ delivery: AppDeliveryChoice) -> BootstrapError? {
        return runtimePresentation.setDefaultRunningDelivery(delivery)
    }

    func forwardDefaultRunningDelivery() {
        runtimePresentation.forwardDefaultRunningDelivery()
    }

    func openManualPairing() {
        runtimePresentation.openManualPairing()
    }

    func dismissSheet() {
        runtimePresentation.dismissSheet()
    }

    func dismissOwnedSheets() {
        runtimePresentation.dismissOwnedSheets()
    }

    func handleOpenURL(_ url: URL) async {
        await runtimePresentation.handleOpenURL(url)
    }
}
