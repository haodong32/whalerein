// ActivityKit glue: resolves the content state and attributes into the shared
// display value, then renders the shared, ActivityKit-free views for every form
// factor. The shared views carry no bundle or localization coupling.

import ActivityKit
import SwiftUI
import WidgetKit

struct SessionLiveActivityWidget: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: SessionActivityAttributes.self) { context in
            SessionLiveActivityLockScreenView(
                model: SessionLiveActivityPresentation.displayModel(for: context),
                destinationURL: SessionLiveActivityPresentation.destinationURL(for: context.attributes)
            )
        } dynamicIsland: { context in
            let model = SessionLiveActivityPresentation.displayModel(for: context)
            let destinationURL = SessionLiveActivityPresentation.destinationURL(
                for: context.attributes
            )
            return DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    SessionActivityBrandMark(size: 20, tint: model.phase.tint, glow: true)
                        .padding(.leading, 6)
                }
                DynamicIslandExpandedRegion(.trailing) {
                    SessionActivityElapsedText(
                        model: model,
                        font: .system(.title2, design: .rounded, weight: .bold),
                        tint: model.phase.tint
                    )
                    .padding(.trailing, 6)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    SessionLiveActivityExpandedBottomView(model: model)
                        .padding(.horizontal, 6)
                        .padding(.top, 2)
                }
            } compactLeading: {
                SessionLiveActivityCompactView(model: model, placement: .leading)
            } compactTrailing: {
                SessionLiveActivityCompactView(model: model, placement: .trailing)
            } minimal: {
                SessionLiveActivityMinimalView(model: model)
            }
            .widgetURL(destinationURL)
            .keylineTint(model.phase.tint)
        }
        .configurationDisplayName(Text("widgetDisplayName"))
        .description(Text("widgetDescription"))
    }
}

private enum SessionLiveActivityPresentation {
    static func displayModel(
        for context: ActivityViewContext<SessionActivityAttributes>
    ) -> SessionActivityDisplayModel {
        let attributes = context.attributes
        let state = context.state
        let phaseLabel = phaseLabel(for: state.phase)
        let pendingLabel = state.pendingCount > 0
            ? pendingLabel(count: state.pendingCount)
            : nil
        // ActivityKit marks content stale when the stale deadline passed
        // without a refresh: the card must say so instead of presenting the
        // old phase as current.
        let staleLabel = context.isStale ? String(localized: "staleHint") : nil
        return SessionActivityDisplayModel(
            phase: state.phase,
            title: attributes.title,
            hostLabel: attributes.hostLabel,
            workspaceLabel: attributes.workspaceLabel,
            agentLabel: attributes.agentLabel,
            phaseLabel: phaseLabel,
            pendingLabel: pendingLabel,
            startedAt: attributes.startedAt,
            hidesTitleOnLockScreen: attributes.hidesTitleOnLockScreen,
            staticElapsedText: nil,
            staleLabel: staleLabel,
            accessibilityLabel: accessibilityLabel(
                title: attributes.title,
                phaseLabel: phaseLabel,
                hostLabel: attributes.hostLabel,
                pendingLabel: pendingLabel,
                staleLabel: staleLabel,
                hidesTitleOnLockScreen: attributes.hidesTitleOnLockScreen
            )
        )
    }

    static func destinationURL(for attributes: SessionActivityAttributes) -> URL {
        DeepLinkRoute(
            target: .session(hostId: attributes.hostId, sessionId: attributes.sessionId)
        ).url
    }

    /// The label describes the phase and host only; the title is replaced by the
    /// phase label in privacy mode so VoiceOver matches the visible surface.
    private static func accessibilityLabel(
        title: String,
        phaseLabel: String,
        hostLabel: String,
        pendingLabel: String?,
        staleLabel: String?,
        hidesTitleOnLockScreen: Bool
    ) -> String {
        var parts = [hidesTitleOnLockScreen ? phaseLabel : title, phaseLabel]
        if !hostLabel.isEmpty {
            parts.append(hostLabel)
        }
        if let pendingLabel {
            parts.append(pendingLabel)
        }
        if let staleLabel {
            parts.append(staleLabel)
        }
        return parts.joined(separator: ", ")
    }

    private static func phaseLabel(for phase: SessionActivityPhaseValue) -> String {
        switch phase {
        case .running:
            return String(localized: "phaseRunning")
        case .awaitingApproval:
            return String(localized: "phaseApproval")
        case .awaitingQuestion:
            return String(localized: "phaseQuestion")
        case .completed:
            return String(localized: "phaseCompleted")
        case .failed:
            return String(localized: "phaseFailed")
        }
    }

    private static func pendingLabel(count: Int) -> String {
        String(format: String(localized: "pendingCountFormat"), count)
    }
}
