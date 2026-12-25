// Shared visual primitives for Live Activity and Dynamic Island surfaces.
// Kept separate from the form-factor containers so every view file stays well
// within the 300-line budget.

import SwiftUI
import WidgetKit

extension SessionActivityPhaseValue {
    var symbolName: String {
        switch self {
        case .running:
            return "sparkles"
        case .awaitingApproval:
            return "hand.raised.fill"
        case .awaitingQuestion:
            return "questionmark.bubble.fill"
        case .completed:
            return "checkmark.circle.fill"
        case .failed:
            return "exclamationmark.triangle.fill"
        }
    }

    /// Semantic tint per phase: WhaleRein brand blue while running, amber for
    /// approvals, indigo for questions, green for completion, red for failures.
    var tint: Color {
        switch self {
        case .running:
            return .accentColor
        case .awaitingApproval:
            return .orange
        case .awaitingQuestion:
            return .indigo
        case .completed:
            return .green
        case .failed:
            return .red
        }
    }
}

struct SessionActivityBrandMark: View {
    var size: CGFloat
    var tint: Color
    var glow: Bool = false

    var body: some View {
        Image("WhaleReinMark")
            .renderingMode(.template)
            .resizable()
            .scaledToFit()
            .frame(width: size, height: size)
            .foregroundStyle(tint)
            .shadow(color: glow ? tint.opacity(0.45) : .clear, radius: glow ? 5 : 0)
            .accessibilityHidden(true)
    }
}

struct SessionActivityElapsedText: View {
    let model: SessionActivityDisplayModel
    var font: Font = .system(.title2, design: .rounded, weight: .bold)
    var tint: Color = .primary

    var body: some View {
        Group {
            if let staticElapsedText = model.staticElapsedText {
                Text(staticElapsedText)
            } else {
                Text(
                    timerInterval: model.startedAt...Date.distantFuture,
                    countsDown: false,
                    showsHours: true
                )
            }
        }
        .font(font.monospacedDigit())
        .foregroundStyle(tint)
        .lineLimit(1)
        .accessibilityHidden(true)
    }
}

/// Hairline native accent bar at the bottom of the card: gives visual weight
/// and phase recognition without introducing web-style boxed borders.
struct SessionActivityAccentTrack: View {
    let phase: SessionActivityPhaseValue

    private var fillFraction: CGFloat {
        switch phase {
        case .running: return 0.62
        case .awaitingApproval, .awaitingQuestion: return 0.78
        case .completed, .failed: return 1.0
        }
    }

    var body: some View {
        GeometryReader { proxy in
            let width = max(12, proxy.size.width * fillFraction)
            ZStack(alignment: .leading) {
                Capsule().fill(phase.tint.opacity(0.16))
                Capsule()
                    .fill(
                        LinearGradient(
                            colors: [phase.tint.opacity(0.55), phase.tint],
                            startPoint: .leading,
                            endPoint: .trailing
                        )
                    )
                    .frame(width: width)
            }
        }
        .frame(height: 3.5)
        .accessibilityHidden(true)
    }
}

struct SessionActivityAmbientWash: View {
    let tint: Color

    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        LinearGradient(
            colors: [
                tint.opacity(colorScheme == .dark ? 0.16 : 0.10),
                tint.opacity(colorScheme == .dark ? 0.04 : 0.02),
                .clear,
            ],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
        .accessibilityHidden(true)
    }
}

struct SessionActivityStatusRow: View {
    let model: SessionActivityDisplayModel
    var compact: Bool

    var body: some View {
        HStack(alignment: .center, spacing: 6) {
            Image(systemName: model.phase.symbolName)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(model.phase.tint)
            Text(model.phaseLabel)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(model.phase.tint)
                .lineLimit(1)
                .minimumScaleFactor(0.85)
            if let staleLabel = model.staleLabel {
                // ActivityKit reports `.isStale` when the phase could no longer
                // be refreshed; keep the semantic tint and add the hint so the
                // card never presents a stale phase as current.
                HStack(spacing: 3) {
                    Image(systemName: "clock.arrow.circlepath")
                        .font(.caption2.weight(.semibold))
                    Text(staleLabel)
                        .font(.caption2.weight(.medium))
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                }
                .foregroundStyle(.secondary)
            }
            Spacer(minLength: 8)
            if let pendingLabel = model.pendingLabel {
                Text(pendingLabel)
                    .font(.system(.caption2, design: .rounded, weight: .bold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(model.phase.tint, in: Capsule())
            } else if !compact, let agentLabel = model.agentLabel, !agentLabel.isEmpty {
                Text(agentLabel)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .accessibilityHidden(true)
    }
}

/// Compact-island stale glyph. The island trailing region is too narrow for the
/// localized hint, so it shows the refresh symbol; the form factor's
/// accessibility label still carries the localized stale text.
struct SessionActivityStaleGlyph: View {
    var body: some View {
        Image(systemName: "clock.arrow.circlepath")
            .font(.caption2.weight(.bold))
            .foregroundStyle(.secondary)
            .accessibilityHidden(true)
    }
}
