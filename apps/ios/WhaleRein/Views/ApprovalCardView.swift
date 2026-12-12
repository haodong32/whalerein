// Approval card backed directly by Core's ApprovalItem snapshot.

import SwiftUI
import WhaleReinMobile

struct ApprovalCardView: View {
    let bridge: AppStateBridge
    let approval: ApprovalItem
    var pager: PendingSlotPager? = nil
    @State private var feedback = 0

    private var isPending: Bool {
        approval.state.lowercased().contains("pending")
    }
    private var isResolving: Bool { bridge.resolvingApprovalId == approval.approvalId }
    private var isOnline: Bool {
        let hostId = bridge.openHostId
        return !hostId.isEmpty
            && bridge.hostStatus(for: hostId, fallbackOnline: true).isOnline
            && bridge.conversation?.availability == .live
            && bridge.conversation?.watch.ended != true
    }
    private var canAct: Bool {
        isPending && bridge.resolvingApprovalId == nil && isOnline
    }
    private var hasDetails: Bool {
        !approval.toolName.isEmpty || !approval.reviewAction.isEmpty || !approval.reviewTarget.isEmpty || !approval.reviewImpact.isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Label(L10n.approvalTitle.key, systemImage: "hand.raised.fill")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                Spacer(minLength: 4)
                if !isPending {
                    Text(verbatim: statusText)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(statusColor)
                        .accessibilityIdentifier("approval.state.\(approval.approvalId)")
                }
                if let pager {
                    PendingSlotPagerControls(pager: pager)
                }
            }

            if !approval.reason.isEmpty {
                Text(verbatim: approval.reason)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }

            if hasDetails {
                VStack(alignment: .leading, spacing: 4) {
                    if !approval.toolName.isEmpty {
                        Text(verbatim: approval.toolName)
                            .font(.footnote.monospaced().weight(.semibold))
                            .foregroundStyle(.primary)
                    }
                    if !approval.reviewAction.isEmpty {
                        Text(verbatim: approval.reviewAction)
                            .font(.footnote)
                            .foregroundStyle(.primary)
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
                .padding(.horizontal, 12)
                .padding(.vertical, 9)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            }

            if isPending {
                HStack(spacing: 10) {
                    Button(role: .destructive) {
                        feedback += 1
                        Task { await bridge.resolveApproval(id: approval.approvalId, allow: false) }
                    } label: {
                        Text(L10n.approvalReject.key)
                            .font(.subheadline.weight(.semibold))
                            .frame(maxWidth: .infinity)
                    }
                    .glassButtonStyle()
                    .disabled(!canAct)
                    .accessibilityIdentifier("approval.deny.\(approval.approvalId)")

                    Button {
                        feedback += 1
                        Task { await bridge.resolveApproval(id: approval.approvalId, allow: true) }
                    } label: {
                        HStack(spacing: 6) {
                            if isResolving {
                                ProgressView().controlSize(.small)
                            }
                            Text(L10n.approvalAllowOnce.key)
                                .font(.subheadline.weight(.semibold))
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .glassButtonStyle(prominent: true)
                    .disabled(!canAct)
                    .accessibilityIdentifier("approval.allow.\(approval.approvalId)")
                }
                if !isOnline {
                    Text(L10n.approvalOffline.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color(.secondarySystemGroupedBackground),
            in: RoundedRectangle(cornerRadius: 20, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .stroke(Color(.separator).opacity(0.35), lineWidth: 0.5)
        )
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
