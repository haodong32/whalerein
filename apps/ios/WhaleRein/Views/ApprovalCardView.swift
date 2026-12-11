// Approval card backed directly by Core's ApprovalItem snapshot.

import SwiftUI
import WhaleReinMobile

struct ApprovalCardView: View {
    let bridge: AppStateBridge
    let approval: ApprovalItem
    @State private var feedback = 0

    private var isPending: Bool {
        approval.state.lowercased().contains("pending")
    }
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
                if !isPending {
                    Text(verbatim: statusText)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(statusColor)
                        .accessibilityIdentifier("approval.state.\(approval.approvalId)")
                }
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
                        feedback += 1
                        Task { await bridge.resolveApproval(id: approval.approvalId, allow: true) }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!canAct)
                    .accessibilityIdentifier("approval.allow.\(approval.approvalId)")

                    Button(L10n.approvalReject.key, role: .destructive) {
                        feedback += 1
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
        .sensoryFeedback(.success, trigger: feedback)
    }

    private var statusText: String {
        let state = approval.state.lowercased()
        if state.contains("pending") { return L10n.approvalPending.string }
        if state.contains("allowed") || state.contains("approved") {
            return L10n.approvalAllowed.string
        }
        if state.contains("denied") || state.contains("rejected") {
            return L10n.approvalRejected.string
        }
        if state.contains("expired") { return L10n.approvalExpired.string }
        return L10n.approvalPending.string
    }

    private var statusColor: Color {
        let state = approval.state.lowercased()
        if state.contains("pending") { return .orange }
        if state.contains("allowed") || state.contains("approved") { return .green }
        if state.contains("denied") || state.contains("rejected") { return .red }
        return .secondary
    }
}
