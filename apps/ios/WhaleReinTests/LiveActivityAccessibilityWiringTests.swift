// Source guardrails for the Live Activity / Dynamic Island accessibility
// wiring.
//
// The VoiceOver tree of a WidgetKit extension is not observable from the
// snapshot or unit targets, so the grouping and affordance decisions are
// locked at the source boundary:
//
// - The compact island's leading brand mark is decorative; only the trailing
//   status announces the state, so the full label is never read twice.
// - The expanded island's shared bottom content owns the label and the button
//   trait (the widget's leading brand mark and trailing timer are hidden).
// - Every surface that opens the card's `widgetURL` advertises a button.
// - Every text-bearing form factor clamps Dynamic Type at `.accessibility1`
//   inside the shared view, not only in the snapshot composite.
//
// Actual VoiceOver grouping/activation still needs a physical-device pass
// (docs/ios.md "VoiceOver verification"); these guardrails keep the code from
// silently drifting away from the intended grouping.

import Foundation
import Testing

@Suite("Live Activity accessibility wiring")
struct LiveActivityAccessibilityWiringTests {
    private static let contentViewsPath = "SharedLiveActivity/SessionLiveActivityContentViews.swift"
    private static let widgetPath = "WhaleReinWidgets/SessionLiveActivityWidget.swift"
    private static let labelModifier = ".accessibilityLabel(model.accessibilityLabel)"
    private static let buttonTrait = ".accessibilityAddTraits(.isButton)"
    private static let typeClamp = ".dynamicTypeSize(.xSmall ... .accessibility1)"

    private static func iosRoot() -> URL? {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<4 {
            let candidate = directory.appendingPathComponent("SharedLiveActivity", isDirectory: true)
            if FileManager.default.fileExists(atPath: candidate.path) {
                return directory
            }
            directory.deleteLastPathComponent()
        }
        return nil
    }

    private func source(_ relativePath: String) throws -> String {
        let root = try #require(
            Self.iosRoot(),
            "apps/ios source root not found from #filePath"
        )
        return try String(
            contentsOf: root.appendingPathComponent(relativePath),
            encoding: .utf8
        )
    }

    /// Slice `text` from the first occurrence of `start` up to `end` (exclusive).
    private func slice(
        _ text: String,
        from start: String,
        to end: String
    ) throws -> String {
        let startRange = try #require(
            text.range(of: start),
            "\(start) not found"
        )
        let remainder = text[startRange.lowerBound...]
        let endRange = try #require(
            remainder.range(of: end),
            "\(end) not found after \(start)"
        )
        return String(remainder[..<endRange.lowerBound])
    }

    @Test("compact island announces the state once, from the trailing status")
    func compactIslandLabelsOnlyTheTrailingStatus() throws {
        let source = try source(Self.contentViewsPath)
        let compact = try slice(
            source,
            from: "struct SessionLiveActivityCompactView",
            to: "struct SessionLiveActivityMinimalView"
        )
        let leading = try slice(compact, from: "case .leading:", to: "case .trailing:")
        let trailing = try slice(compact, from: "case .trailing:", to: "}")
        #expect(
            !leading.contains("accessibilityLabel("),
            "the leading brand mark is decorative and must not announce the state"
        )
        #expect(
            leading.contains("accessibilityHidden(true)"),
            "the leading brand mark must be hidden from VoiceOver"
        )
        #expect(trailing.contains(Self.labelModifier))
        #expect(trailing.contains(Self.buttonTrait))
        #expect(
            compact.components(separatedBy: Self.labelModifier).count - 1 == 1,
            "the compact presentation must carry the full label exactly once"
        )
        #expect(compact.contains(Self.typeClamp), "the compact island must clamp Dynamic Type")
    }

    @Test("expanded island label, button trait and clamp live on the shared bottom content")
    func expandedIslandOwnsLabelAndClampOnBottomContent() throws {
        let source = try source(Self.contentViewsPath)
        let bottom = try slice(
            source,
            from: "struct SessionLiveActivityExpandedBottomView",
            to: "struct SessionLiveActivityExpandedView"
        )
        #expect(bottom.contains(Self.labelModifier))
        #expect(bottom.contains(Self.buttonTrait))
        #expect(bottom.contains(Self.typeClamp))
        #expect(
            !bottom.contains(".accessibilityHidden(true)"),
            "the bottom content is the expanded island's accessible element"
        )

        let composite = try slice(
            source,
            from: "struct SessionLiveActivityExpandedView",
            to: "enum SessionLiveActivityCompactPlacement"
        )
        #expect(
            !composite.contains("accessibilityLabel("),
            "the composite must not duplicate the label the shared bottom content owns"
        )
        #expect(composite.contains(Self.typeClamp))
    }

    @Test("lock screen and minimal card carry the label and button trait")
    func cardSurfacesAnnounceStateAndButtonAffordance() throws {
        let source = try source(Self.contentViewsPath)
        let lockScreen = try slice(
            source,
            from: "struct SessionLiveActivityLockScreenView",
            to: "struct SessionLiveActivityExpandedBottomView"
        )
        #expect(lockScreen.contains(Self.labelModifier))
        #expect(lockScreen.contains(Self.buttonTrait))

        let minimalStart = try #require(source.range(of: "struct SessionLiveActivityMinimalView"))
        let minimal = String(source[minimalStart.lowerBound...])
        #expect(minimal.contains(Self.labelModifier))
        #expect(minimal.contains(Self.buttonTrait))
    }

    @Test("widget expanded regions clamp like the golden composite")
    func widgetExpandedRegionsClampDynamicType() throws {
        let widget = try source(Self.widgetPath)
        #expect(widget.contains("SessionLiveActivityExpandedBottomView(model: model)"))
        #expect(widget.contains(Self.typeClamp))
        #expect(
            widget.components(separatedBy: Self.typeClamp).count - 1 >= 1,
            "the decorative expanded trailing timer must clamp too"
        )
    }
}
