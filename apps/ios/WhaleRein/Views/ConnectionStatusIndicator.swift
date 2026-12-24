// One app-wide presentation for Host and Agent reachability.
//
// The four-tier model is: healthy, transient (grace window), confirmed
// offline (Host or Agent) and terminal. Every surface renders this one value;
// no view derives its own connection copy from Core state.

import SwiftUI

enum ConnectionPresentation: Equatable {
    case healthy(agentCount: Int?)
    case degraded(agentCount: Int?)
    case connecting
    case reconnecting
    case hostOffline(cached: Bool)
    case agentOffline(name: String?)
    case terminal(code: String)

    var isHealthy: Bool {
        if case .healthy = self { return true }
        return false
    }

    var isTransient: Bool {
        switch self {
        case .connecting, .reconnecting:
            return true
        default:
            return false
        }
    }

    /// Project one Core Host status into the shared presentation.
    static func host(
        _ status: HostConnectionStatus,
        agentCount: Int?,
        showingCached: Bool
    ) -> ConnectionPresentation {
        switch status {
        case .connected:
            return .healthy(agentCount: agentCount)
        case .degraded:
            return .degraded(agentCount: agentCount)
        case .unknown, .connecting:
            return .connecting
        case .reconnecting:
            return .reconnecting
        case .disconnected, .offline:
            return .hostOffline(cached: showingCached)
        case .unavailable(let code):
            return .terminal(code: code)
        }
    }
}

struct ConnectionStatusIndicator: View {
    enum Style: Equatable {
        case full
        case compact
    }

    let presentation: ConnectionPresentation
    var style: Style = .full
    /// Keep the previous healthy state during a short transient so a single
    /// dropped frame or reconnect does not flash the whole surface.
    var grace: Duration = .milliseconds(1800)

    @State private var visible: ConnectionPresentation
    @State private var pendingGrace = false

    init(
        presentation: ConnectionPresentation,
        style: Style = .full,
        grace: Duration = .milliseconds(1800)
    ) {
        self.presentation = presentation
        self.style = style
        self.grace = grace
        _visible = State(initialValue: presentation)
    }

    var body: some View {
        HStack(spacing: 6) {
            statusGlyph
            if style == .full || !shown.isHealthy {
                Text(verbatim: label)
                    .font(style == .full ? .footnote.weight(.medium) : .caption.weight(.medium))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .task(id: presentation) {
            // Only apply the grace window when dropping from healthy into a
            // transient state; confirmed offline/terminal states appear at once.
            guard visible.isHealthy, presentation.isTransient else {
                pendingGrace = false
                visible = presentation
                return
            }
            pendingGrace = true
            try? await Task.sleep(for: grace)
            guard !Task.isCancelled else { return }
            pendingGrace = false
            visible = presentation
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel(Text(verbatim: label))
        .accessibilityIdentifier("connection.status")
    }

    @ViewBuilder
    private var statusGlyph: some View {
        if shown.isTransient {
            ProgressView()
                .controlSize(.mini)
                .tint(.secondary)
                .scaleEffect(0.75)
                .frame(width: 15, height: 15)
                .accessibilityHidden(true)
        } else if case .hostOffline = shown {
            Image(systemName: "wifi.slash")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
                .frame(width: 12, height: 12)
                .accessibilityHidden(true)
        } else {
            ZStack {
                if showsHalo {
                    Circle()
                        .fill(dotColor.opacity(0.22))
                        .frame(width: 12, height: 12)
                }
                Circle()
                    .fill(dotColor)
                    .frame(width: 6, height: 6)
            }
            .frame(width: showsHalo ? 12 : 8, height: 12)
            .accessibilityHidden(true)
        }
    }

    private var shown: ConnectionPresentation {
        pendingGrace ? visible : presentation
    }

    private var showsHalo: Bool {
        switch shown {
        case .degraded, .terminal:
            return true
        case .healthy, .connecting, .reconnecting, .hostOffline, .agentOffline:
            return false
        }
    }

    private var dotColor: Color {
        switch shown {
        case .healthy:
            return .green
        case .degraded, .connecting, .reconnecting:
            return .orange
        case .hostOffline, .agentOffline:
            return Color(.tertiaryLabel)
        case .terminal:
            return .red
        }
    }

    private var label: String {
        switch shown {
        case .healthy(let count), .degraded(let count):
            guard let count else {
                return L10nKey.cloudHostOnline.string
            }
            return String.localizedStringWithFormat(
                NSLocalizedString(L10nKey.sessionsStatusOnlineAgents.rawValue, comment: ""),
                Int64(count)
            )
        case .connecting:
            return L10nKey.sessionsStatusConnecting.string
        case .reconnecting:
            return L10n.conversationConnectionReconnecting.string
        case .hostOffline(let cached):
            return cached
                ? L10nKey.sessionsStatusOfflineCached.string
                : L10n.conversationConnectionOffline.string
        case .agentOffline(let name):
            if let name, !name.isEmpty {
                return "\(name) \(L10n.sessionsAgentOffline.string)"
            }
            return L10n.conversationOfflineAgent.string
        case .terminal(let code):
            return L10nKey.hostConnectionErrorKey(for: code).string
        }
    }
}
