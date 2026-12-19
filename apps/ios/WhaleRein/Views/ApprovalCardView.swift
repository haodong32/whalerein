// Compact Liquid Glass prompt bar and native HIG sheet for pending approvals.

import SwiftUI
import WhaleReinMobile

struct ApprovalCardView: View {
    let bridge: AppStateBridge
    let approval: ApprovalItem
    var pager: PendingSlotPager? = nil

    @State private var showsSheet = false
    @State private var feedback = 0

    private var isPending: Bool {
        approval.actionable
    }
    private var isResolving: Bool { bridge.isResolvingApproval(approval.approvalId) }
    private var isOnline: Bool {
        bridge.conversation?.availability == .live
    }
    private var canAct: Bool {
        isPending && !bridge.isResolvingApproval(approval.approvalId) && isOnline
    }
    private var previewDetail: String {
        if !approval.toolName.isEmpty { return approval.toolName }
        if !approval.reviewAction.isEmpty { return approval.reviewAction }
        if !approval.reason.isEmpty { return approval.reason }
        return L10n.approvalTitle.string
    }

    var body: some View {
        HStack(spacing: 10) {
            Button {
                showsSheet = true
            } label: {
                HStack(spacing: 10) {
                    Image(systemName: "hand.raised.fill")
                        .font(.title3)
                        .foregroundStyle(.orange)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(L10n.approvalTitle.key)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        Text(verbatim: previewDetail)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    if isResolving {
                        ProgressView().controlSize(.small)
                    } else if pager == nil {
                        Image(systemName: "chevron.right")
                            .font(.footnote.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if let pager, !isResolving {
                PendingSlotPagerControls(pager: pager)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .liquidGlass(in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("approval.\(approval.approvalId)")
        .sensoryFeedback(.success, trigger: feedback)
        .sheet(isPresented: $showsSheet) {
            approvalSheet
                .privacyShieldFromEnvironment()
        }
    }

    private var approvalSheet: some View {
        NavigationStack {
            List {
                if !isOnline {
                    Section {
                        Label(L10n.approvalOffline.key, systemImage: "wifi.slash")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
                if !approval.reason.isEmpty {
                    Section {
                        Text(verbatim: approval.reason)
                            .font(.body)
                    }
                }
                Section {
                    if !approval.toolName.isEmpty {
                        LabeledContent(L10n.conversationToolFallback.key) {
                            Text(verbatim: approval.toolName).font(.body.monospaced())
                        }
                    }
                    if !approval.reviewAction.isEmpty {
                        Text(verbatim: approval.reviewAction).font(.subheadline)
                    }
                    if !approval.reviewTarget.isEmpty {
                        Text(verbatim: approval.reviewTarget)
                            .font(.footnote.monospaced())
                            .foregroundStyle(.secondary)
                    }
                    if !approval.reviewImpact.isEmpty {
                        Text(verbatim: approval.reviewImpact)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
                if isPending {
                    Section {
                        Button(role: .destructive) {
                            feedback += 1
                            Task {
                                await bridge.resolveApproval(id: approval.approvalId, allow: false)
                                if bridge.conversationActionError == nil { showsSheet = false }
                            }
                        } label: {
                            Text(L10n.approvalReject.key).frame(maxWidth: .infinity)
                        }
                        .disabled(!canAct)
                        .accessibilityIdentifier("approval.deny.\(approval.approvalId)")
                    }
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle(L10n.approvalTitle.key)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.commonClose.key) { showsSheet = false }
                }
                if isPending {
                    ToolbarItem(placement: .confirmationAction) {
                        if isResolving {
                            ProgressView()
                        } else {
                            Button(L10n.approvalAllowOnce.key) {
                                feedback += 1
                                Task {
                                    await bridge.resolveApproval(id: approval.approvalId, allow: true)
                                    if bridge.conversationActionError == nil { showsSheet = false }
                                }
                            }
                            .disabled(!canAct)
                            .accessibilityIdentifier("approval.allow.\(approval.approvalId)")
                        }
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}
