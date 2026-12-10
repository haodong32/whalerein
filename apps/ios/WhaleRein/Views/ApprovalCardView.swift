// Approval card backed directly by Core's ApprovalItem snapshot.

import SwiftUI
import WhaleReinMobile

struct ApprovalCardView: View {
    let bridge: AppStateBridge
    let approval: ApprovalItem

    private var isPending: Bool { approval.state == "pending" }
    private var isResolving: Bool { bridge.resolvingApprovalId == approval.approvalId }
    private var isOnline: Bool {
        let hostId = bridge.openHostId
        return !hostId.isEmpty && bridge.hostStatus(for: hostId, fallbackOnline: true).isOnline
            && bridge.conversation?.watch.ended != true
    }
    private var canAct: Bool {
        isPending && bridge.resolvingApprovalId == nil && isOnline
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Label(L10n.approvalTitle.key, systemImage: "hand.raised")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text(verbatim: statusText)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(statusColor)
                    .accessibilityIdentifier("approval.state.\(approval.approvalId)")
            }

            if !approval.toolName.isEmpty {
                Text(verbatim: approval.toolName)
                    .font(.subheadline.monospaced())
            }
            if !approval.reason.isEmpty {
                Text(verbatim: approval.reason)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            if !approval.reviewAction.isEmpty || !approval.reviewTarget.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    if !approval.reviewAction.isEmpty {
                        Text(verbatim: approval.reviewAction).font(.caption)
                    }
                    if !approval.reviewTarget.isEmpty {
                        Text(verbatim: approval.reviewTarget)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                    }
                    if !approval.reviewImpact.isEmpty {
                        Text(verbatim: approval.reviewImpact)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }

            if isPending {
                HStack(spacing: 12) {
                    Button(L10n.approvalAllowOnce.key) {
                        Task { await bridge.resolveApproval(id: approval.approvalId, allow: true) }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!canAct)
                    .accessibilityIdentifier("approval.allow.\(approval.approvalId)")

                    Button(L10n.approvalReject.key, role: .destructive) {
                        Task { await bridge.resolveApproval(id: approval.approvalId, allow: false) }
                    }
                    .buttonStyle(.bordered)
                    .disabled(!canAct)
                    .accessibilityIdentifier("approval.deny.\(approval.approvalId)")

                    if isResolving {
                        ProgressView().controlSize(.small)
                    }
                }
                if !isOnline {
                    Text(L10n.approvalOffline.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 12))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("approval.\(approval.approvalId)")
    }

    private var statusText: String {
        switch approval.state {
        case "pending": return L10n.approvalPending.string
        case "allowed", "approved": return L10n.approvalAllowed.string
        case "denied", "rejected": return L10n.approvalRejected.string
        case "expired": return L10n.approvalExpired.string
        default: return approval.state
        }
    }

    private var statusColor: Color {
        switch approval.state {
        case "pending": return .orange
        case "allowed", "approved": return .green
        case "denied", "rejected": return .red
        default: return .secondary
        }
    }
}
