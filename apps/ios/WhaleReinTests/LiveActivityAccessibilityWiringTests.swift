// Behavioral and structural tests for Live Activity / Dynamic Island
// accessibility and Dynamic Type policy.
//
// Every surface shares `SessionLiveActivitySurface` via
// `.sessionLiveActivitySurface(_:model:)`, so these tests verify both:
// - the typed surface policy (compact trailing-only announcement, expanded
//   bottom label/button ownership, card surfaces, and Dynamic Type clamping),
// - `SessionActivityDisplayModel.accessibilityLabel` assembly, and
// - live SwiftUI rendering in `UIHostingController` proving that text-bearing
//   views clamp Dynamic Type at `.accessibility1`.

import SwiftUI
import Testing
import UIKit
@testable import WhaleRein

@Suite("Live Activity accessibility wiring")
@MainActor
struct LiveActivityAccessibilityWiringTests {
    private func makeModel(
        phase: SessionActivityPhaseValue = .running,
        title: String = "Fix the failing build",
        hostLabel: String = "Mac Studio",
        workspaceLabel: String? = "whalerein",
        agentLabel: String? = "DSH",
        phaseLabel: String = "Running",
        pendingLabel: String? = nil,
        hidesTitleOnLockScreen: Bool = false,
        staticElapsedText: String? = "02:14",
        staleLabel: String? = nil
    ) -> SessionActivityDisplayModel {
        SessionActivityDisplayModel(
            phase: phase,
            title: title,
            hostLabel: hostLabel,
            workspaceLabel: workspaceLabel,
            agentLabel: agentLabel,
            phaseLabel: phaseLabel,
            pendingLabel: pendingLabel,
            startedAt: Date(timeIntervalSince1970: 1_700_000_000),
            hidesTitleOnLockScreen: hidesTitleOnLockScreen,
            staticElapsedText: staticElapsedText,
            staleLabel: staleLabel
        )
    }

    private func renderedSize<V: View>(
        of view: V,
        dynamicTypeSize: DynamicTypeSize,
        width: CGFloat? = 320
    ) -> CGSize {
        let controller = UIHostingController(
            rootView: view.environment(\.dynamicTypeSize, dynamicTypeSize)
        )
        let target = CGSize(
            width: width ?? UIView.layoutFittingCompressedSize.width,
            height: UIView.layoutFittingCompressedSize.height
        )
        return controller.sizeThatFits(in: target)
    }

    @Test("compact island announces the state once, from the trailing status")
    func compactIslandLabelsOnlyTheTrailingStatus() {
        let model = makeModel(
            phase: .awaitingApproval,
            phaseLabel: "Needs approval",
            pendingLabel: "2 pending"
        )
        let leadingView = SessionLiveActivityCompactView(model: model, placement: .leading)
        let trailingView = SessionLiveActivityCompactView(model: model, placement: .trailing)

        #expect(leadingView.surface == .compactLeading)
        #expect(trailingView.surface == .compactTrailing)
        #expect(
            leadingView.surface.accessibilityRole == .hidden,
            "the leading brand mark is decorative and must be hidden from VoiceOver"
        )
        #expect(
            leadingView.surface.accessibilityLabel(for: model) == nil,
            "the leading brand mark must not announce the state"
        )
        #expect(trailingView.surface.accessibilityRole == .announcedButton)
        #expect(trailingView.surface.accessibilityLabel(for: model) == model.accessibilityLabel)

        let compactSurfaces: [SessionLiveActivitySurface] = [.compactLeading, .compactTrailing]
        let announcedCount = compactSurfaces.compactMap { $0.accessibilityLabel(for: model) }.count
        #expect(
            announcedCount == 1,
            "the compact presentation must carry the full label exactly once"
        )
        #expect(leadingView.surface.clampsDynamicType)
        #expect(trailingView.surface.clampsDynamicType)
    }

    @Test("expanded island label, button trait and clamp live on the shared bottom content")
    func expandedIslandOwnsLabelAndClampOnBottomContent() {
        let model = makeModel()

        #expect(SessionLiveActivitySurface.expandedBottom.accessibilityRole == .announcedButton)
        #expect(
            SessionLiveActivitySurface.expandedBottom.accessibilityLabel(for: model)
                == model.accessibilityLabel
        )
        #expect(SessionLiveActivitySurface.expandedBottom.clampsDynamicType)

        #expect(SessionLiveActivitySurface.expandedLeading.accessibilityRole == .hidden)
        #expect(SessionLiveActivitySurface.expandedTrailing.accessibilityRole == .hidden)
        #expect(
            SessionLiveActivitySurface.expandedTrailing.clampsDynamicType,
            "the decorative expanded trailing timer must clamp Dynamic Type too"
        )

        #expect(
            SessionLiveActivitySurface.expandedComposite.accessibilityRole == .passthrough,
            "the composite must not duplicate the label the shared bottom content owns"
        )
        #expect(SessionLiveActivitySurface.expandedComposite.accessibilityLabel(for: model) == nil)
        #expect(SessionLiveActivitySurface.expandedComposite.clampsDynamicType)

        let expandedWidgetRegions: [SessionLiveActivitySurface] = [
            .expandedLeading,
            .expandedTrailing,
            .expandedBottom,
        ]
        let announcedCount = expandedWidgetRegions
            .compactMap { $0.accessibilityLabel(for: model) }
            .count
        #expect(announcedCount == 1)
    }

    @Test("lock screen and minimal card carry the label and button affordance")
    func cardSurfacesAnnounceStateAndButtonAffordance() {
        let model = makeModel()

        #expect(SessionLiveActivitySurface.lockScreen.accessibilityRole == .announcedButton)
        #expect(
            SessionLiveActivitySurface.lockScreen.accessibilityLabel(for: model)
                == model.accessibilityLabel
        )
        #expect(SessionLiveActivitySurface.lockScreen.clampsDynamicType)

        #expect(SessionLiveActivitySurface.minimal.accessibilityRole == .announcedButton)
        #expect(
            SessionLiveActivitySurface.minimal.accessibilityLabel(for: model)
                == model.accessibilityLabel
        )
    }

    @Test("display model accessibility label reflects privacy, pending count and stale state")
    func displayModelAccessibilityLabelAssembly() {
        let standard = makeModel(
            phase: .awaitingApproval,
            title: "Ship release",
            hostLabel: "MacBook Pro",
            phaseLabel: "Needs approval",
            pendingLabel: "2 pending",
            staleLabel: "May be outdated"
        )
        #expect(
            standard.accessibilityLabel
                == "Ship release, Needs approval, MacBook Pro, 2 pending, May be outdated"
        )

        let privateCard = makeModel(
            phase: .running,
            title: "Secret task",
            hostLabel: "MacBook Pro",
            phaseLabel: "Running",
            hidesTitleOnLockScreen: true
        )
        #expect(privateCard.primaryTitle == "Running")
        #expect(privateCard.accessibilityLabel == "Running, MacBook Pro")
        #expect(!privateCard.accessibilityLabel.contains("Secret task"))
    }

    @Test("text-bearing Live Activity views clamp Dynamic Type at accessibility1")
    func textBearingViewsClampDynamicTypeBehaviorally() {
        #expect(SessionLiveActivitySurface.dynamicTypeRange == (.xSmall ... .accessibility1))

        let model = makeModel(
            phase: .running,
            title: "Refactor session synchronization state machine",
            hostLabel: "Mac Studio",
            workspaceLabel: "whalerein",
            phaseLabel: "Running",
            staticElapsedText: "14:28"
        )

        let bottomAtClamp = renderedSize(
            of: SessionLiveActivityExpandedBottomView(model: model),
            dynamicTypeSize: .accessibility1
        )
        let bottomBeyondClamp = renderedSize(
            of: SessionLiveActivityExpandedBottomView(model: model),
            dynamicTypeSize: .accessibility5
        )
        #expect(bottomAtClamp == bottomBeyondClamp)

        let lockAtClamp = renderedSize(
            of: SessionLiveActivityLockScreenView(model: model),
            dynamicTypeSize: .accessibility1
        )
        let lockBeyondClamp = renderedSize(
            of: SessionLiveActivityLockScreenView(model: model),
            dynamicTypeSize: .accessibility5
        )
        #expect(lockAtClamp == lockBeyondClamp)

        let expandedAtClamp = renderedSize(
            of: SessionLiveActivityExpandedView(model: model),
            dynamicTypeSize: .accessibility1
        )
        let expandedBeyondClamp = renderedSize(
            of: SessionLiveActivityExpandedView(model: model),
            dynamicTypeSize: .accessibility5
        )
        #expect(expandedAtClamp == expandedBeyondClamp)

        let compactAtClamp = renderedSize(
            of: SessionLiveActivityCompactView(model: model, placement: .trailing),
            dynamicTypeSize: .accessibility1,
            width: nil
        )
        let compactBeyondClamp = renderedSize(
            of: SessionLiveActivityCompactView(model: model, placement: .trailing),
            dynamicTypeSize: .accessibility5,
            width: nil
        )
        #expect(compactAtClamp == compactBeyondClamp)
    }
}
