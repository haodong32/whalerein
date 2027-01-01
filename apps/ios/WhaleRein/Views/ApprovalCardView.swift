// Compact Liquid Glass prompt bar and native HIG sheet for pending approvals.

import SwiftUI
import WhaleReinMobile

struct ApprovalCardView: View {
    let bridge: AppStateBridge
    let approval: ApprovalItem
    var pager: PendingSlotPager? = nil
    var autoPresent: Bool = false
    var onAutoPresentConsumed: (() -> Void)? = nil

    @State private var showsSheet = false
    /// Distinct haptics: allowing is a success, rejecting is a warning.
    @State private var allowFeedback = 0
    @State private var rejectFeedback = 0
    /// Per-row "Copied" confirmation for the detail sheet's clipboard rows.
    @State private var copyFeedback = CopyFeedback()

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
        ApprovalCardPresentation.previewDetail(for: approval)
    }
    private var secondaryPreviewDetail: String? {
        ApprovalCardPresentation.secondaryPreviewDetail(for: approval)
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
                        if let secondaryPreviewDetail {
                            Text(verbatim: secondaryPreviewDetail)
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                    }
                    Spacer(minLength: 4)
                    if isResolving {
                        ProgressView().controlSize(.small)
                    } else {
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
        .sensoryFeedback(.success, trigger: allowFeedback)
        .sensoryFeedback(.warning, trigger: rejectFeedback)
        .sheet(isPresented: $showsSheet) {
            approvalSheet
        }
        .onAppear {
            triggerAutoPresentIfNeeded()
        }
        .onChange(of: autoPresent) { _, _ in
            triggerAutoPresentIfNeeded()
        }
        .onChange(of: showsSheet) { _, isPresented in
            if !isPresented { copyFeedback.reset() }
        }
    }

    private func triggerAutoPresentIfNeeded() {
        guard autoPresent else { return }
        showsSheet = true
        onAutoPresentConsumed?()
    }

    /// The detail sheet content. Internal so the golden-snapshot suite can
    /// present the production sheet in its own sheet harness; the card still
    /// presents it through `.sheet` in the app.
    var approvalSheet: some View {
        NavigationStack {
            List {
                if let errorKey = bridge.conversationActionError {
                    Section {
                        Label(errorKey.key, systemImage: "exclamationmark.triangle.fill")
                            .font(.footnote)
                            .foregroundStyle(.red)
                    }
                } else if !isOnline {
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
                            Text(verbatim: approval.toolName)
                                .font(.body.monospaced())
                                .textSelection(.enabled)
                        }
                    }
                    if !approval.reviewAction.isEmpty {
                        copyableDetailRow(
                            text: approval.reviewAction,
                            key: "reviewAction",
                            font: .subheadline,
                            color: .primary,
                            accessibilityId: "approval.copy.reviewAction.\(approval.approvalId)"
                        )
                    }
                    if !approval.reviewTarget.isEmpty {
                        copyableDetailRow(
                            text: approval.reviewTarget,
                            key: "reviewTarget",
                            font: .footnote.monospaced(),
                            color: .secondary,
                            accessibilityId: "approval.copy.reviewTarget.\(approval.approvalId)"
                        )
                    }
                    if !approval.reviewImpact.isEmpty {
                        Text(verbatim: approval.reviewImpact)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    }
                }
                if isPending {
                    Section {
                        Button(role: .destructive) {
                            Task {
                                await bridge.resolveApproval(id: approval.approvalId, allow: false)
                                if bridge.conversationActionError == nil {
                                    rejectFeedback += 1
                                    showsSheet = false
                                }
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
                                Task {
                                    await bridge.resolveApproval(id: approval.approvalId, allow: true)
                                    if bridge.conversationActionError == nil {
                                        allowFeedback += 1
                                        showsSheet = false
                                    }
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

    /// One selectable detail line with a compact trailing copy affordance. The
    /// icon flips to a checkmark while this row's write is the latest copy.
    private func copyableDetailRow(
        text: String,
        key: String,
        font: Font,
        color: Color,
        accessibilityId: String
    ) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(verbatim: text)
                .font(font)
                .foregroundStyle(color)
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
            Button {
                PlatformPasteboard.setString(text)
                copyFeedback.markCopied(key)
            } label: {
                Image(systemName: copyFeedback.copiedKey == key ? "checkmark" : "doc.on.doc")
                    .font(.caption2)
                    .foregroundStyle(
                        copyFeedback.copiedKey == key ? Color.green : Color.secondary
                    )
                    .frame(width: 36, height: 36)
                    .contentShape(Rectangle())
                    .padding(-4)
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text(L10n.conversationMessageCopy.key))
            .accessibilityIdentifier(accessibilityId)
        }
    }
}
