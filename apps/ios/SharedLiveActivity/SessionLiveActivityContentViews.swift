// Shared live-activity form-factor views. The app target renders these views in
// previews and snapshot tests; the widget target wraps them in its
// ActivityConfiguration. No ActivityKit import belongs here so every form
// factor renders the same deterministic value.

import SwiftUI
import WidgetKit

/// Lock screen / notification center presentation (360x140-ish canvas).
/// Borderless native typography with a soft ambient tint wash, a bold rounded
/// timer focal point, and a hairline semantic progress track.
struct SessionLiveActivityLockScreenView: View {
    let model: SessionActivityDisplayModel
    var destinationURL: URL?

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var sourceLine: String {
        if dynamicTypeSize.isAccessibilitySize { return model.hostLabel }
        if let workspaceLabel = model.workspaceLabel, !workspaceLabel.isEmpty {
            return "\(model.hostLabel) · \(workspaceLabel)"
        }
        return model.hostLabel
    }

    var body: some View {
        let isAX = dynamicTypeSize.isAccessibilitySize
        VStack(alignment: .leading, spacing: isAX ? 5 : 9) {
            HStack(alignment: .center, spacing: 6) {
                SessionActivityBrandMark(size: 16, tint: model.phase.tint, glow: true)
                Text(sourceLine)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Spacer(minLength: 8)
                SessionActivityElapsedText(
                    model: model,
                    font: .system(.title3, design: .rounded, weight: .bold),
                    tint: model.phase.tint
                )
            }
            Text(model.primaryTitle)
                .font(.headline.weight(.bold))
                .foregroundStyle(.primary)
                .lineLimit(1)
            VStack(spacing: isAX ? 4 : 7) {
                SessionActivityStatusRow(
                    model: model,
                    compact: isAX
                )
                SessionActivityAccentTrack(phase: model.phase)
            }
        }
        .padding(.horizontal, 18)
        .padding(.vertical, isAX ? 8 : 14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
        .background(SessionActivityAmbientWash(tint: model.phase.tint))
        .sessionLiveActivitySurface(.lockScreen, model: model)
        .widgetURL(destinationURL)
    }
}

/// Dynamic Island expanded bottom content, shared by the live widget's
/// `.bottom` region and the golden-snapshot composite below.
///
/// This view owns the expanded island's VoiceOver element: the widget's
/// leading brand mark and trailing timer are decorative and hidden, so the
/// bottom content is the one place that announces the state. It also clamps
/// Dynamic Type itself, so the live widget (which does not wrap its regions in
/// the composite's environment) renders the same typography as the golden.
struct SessionLiveActivityExpandedBottomView: View {
    let model: SessionActivityDisplayModel

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var subtitle: String {
        if dynamicTypeSize.isAccessibilitySize { return model.hostLabel }
        if let workspaceLabel = model.workspaceLabel, !workspaceLabel.isEmpty {
            return "\(model.hostLabel) · \(workspaceLabel)"
        }
        return model.hostLabel
    }

    var body: some View {
        let isAX = dynamicTypeSize.isAccessibilitySize
        VStack(alignment: .leading, spacing: isAX ? 4 : 8) {
            VStack(alignment: .leading, spacing: isAX ? 1 : 2) {
                Text(model.primaryTitle)
                    .font(.headline.weight(.bold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            VStack(spacing: isAX ? 4 : 6) {
                SessionActivityStatusRow(
                    model: model,
                    compact: isAX
                )
                SessionActivityAccentTrack(phase: model.phase)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .sessionLiveActivitySurface(.expandedBottom, model: model)
    }
}

/// Dynamic Island expanded composite (360x160-ish canvas) mirroring the live
/// `.leading` / `.trailing` / `.bottom` regions for previews and snapshots.
struct SessionLiveActivityExpandedView: View {
    let model: SessionActivityDisplayModel
    var destinationURL: URL?

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    var body: some View {
        let isAX = dynamicTypeSize.isAccessibilitySize
        VStack(alignment: .leading, spacing: isAX ? 4 : 10) {
            HStack(alignment: .center) {
                SessionActivityBrandMark(size: 20, tint: model.phase.tint, glow: true)
                Spacer(minLength: 8)
                SessionActivityElapsedText(
                    model: model,
                    font: .system(.title2, design: .rounded, weight: .bold),
                    tint: model.phase.tint
                )
            }
            SessionLiveActivityExpandedBottomView(model: model)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, isAX ? 8 : 14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
        .background(SessionActivityAmbientWash(tint: model.phase.tint))
        .sessionLiveActivitySurface(.expandedComposite, model: model)
        .widgetURL(destinationURL)
    }
}

enum SessionLiveActivityCompactPlacement: Sendable {
    case leading
    case trailing
}

/// Dynamic Island compact presentation: single glowing brand mark on leading;
/// rounded timer, compact attention badge, or terminal symbol on trailing.
///
/// The two regions are separate Dynamic Island elements. The leading brand
/// mark is decorative, so only the trailing status announces the full state;
/// labelling both would read the session twice. The trailing status opens the
/// same deep link as the card, hence the button trait.
struct SessionLiveActivityCompactView: View {
    let model: SessionActivityDisplayModel
    var placement: SessionLiveActivityCompactPlacement = .leading

    var surface: SessionLiveActivitySurface {
        switch placement {
        case .leading: return .compactLeading
        case .trailing: return .compactTrailing
        }
    }

    var body: some View {
        Group {
            switch placement {
            case .leading:
                SessionActivityBrandMark(size: 17, tint: model.phase.tint, glow: true)
            case .trailing:
                trailingContent
            }
        }
        .sessionLiveActivitySurface(surface, model: model)
    }

    @ViewBuilder
    private var trailingContent: some View {
        HStack(spacing: 3) {
            if model.isStale {
                SessionActivityStaleGlyph()
            }
            trailingStatus
        }
    }

    @ViewBuilder
    private var trailingStatus: some View {
        if model.phase.needsAttention {
            HStack(spacing: 3) {
                Image(systemName: model.phase.symbolName).font(.caption2.weight(.bold))
                if let count = model.compactPendingCount {
                    Text(count)
                        .font(.system(.caption2, design: .rounded, weight: .bold).monospacedDigit())
                }
            }
            .foregroundStyle(model.phase.tint)
        } else if model.phase.isTerminal {
            Image(systemName: model.phase.symbolName)
                .font(.caption.weight(.semibold))
                .foregroundStyle(model.phase.tint)
        } else {
            SessionActivityElapsedText(
                model: model,
                font: .system(.caption, design: .rounded, weight: .bold),
                tint: model.phase.tint
            )
        }
    }
}

/// Dynamic Island minimal presentation: single glowing brand mark.
struct SessionLiveActivityMinimalView: View {
    let model: SessionActivityDisplayModel

    var body: some View {
        SessionActivityBrandMark(size: 17, tint: model.phase.tint, glow: true)
            .sessionLiveActivitySurface(.minimal, model: model)
    }
}
