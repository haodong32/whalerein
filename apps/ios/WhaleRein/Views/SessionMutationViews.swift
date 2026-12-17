// Scoped mutation receipts shown beside create/fork/select outcomes.

import SwiftUI
import WhaleReinMobile

struct MutationReceiptView: View {
    let status: MutationStatus
    var reasonCode: String? = nil
    var warningCode: String? = nil
    var phase: String? = nil
    var operationId: String? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label(labelKey.string, systemImage: icon)
                .foregroundStyle(color)
                .accessibilityIdentifier("receipt.status")
            if let reason = reasonCode, !reason.isEmpty {
                Text(verbatim: reason)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("receipt.reason")
            }
            if let warning = warningCode, !warning.isEmpty {
                Text(verbatim: warning)
                    .font(.caption.monospaced())
                    .foregroundStyle(.orange)
                    .accessibilityIdentifier("receipt.warning")
            }
            if let phase, !phase.isEmpty {
                Text(verbatim: phase)
                    .font(.caption.monospaced())
                    .foregroundStyle(.tertiary)
            }
            if let operationId, !operationId.isEmpty {
                Text(verbatim: operationId)
                    .font(.caption2.monospaced())
                    .foregroundStyle(.tertiary)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("receipt.operationId")
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("receipt")
    }

    private var labelKey: L10nKey {
        switch status {
        case .confirmed: return .sessionsReceiptConfirmed
        case .failed: return .sessionsReceiptFailed
        case .uncertain: return .sessionsReceiptUncertain
        case .idle, .submitting: return .sessionsReceiptSubmitted
        }
    }

    private var icon: String {
        switch status {
        case .confirmed: return "checkmark.circle"
        case .failed: return "xmark.octagon"
        case .uncertain: return "questionmark.circle"
        case .idle, .submitting: return "clock"
        }
    }

    private var color: Color {
        switch status {
        case .confirmed: return .green
        case .failed: return .red
        case .uncertain: return .orange
        case .idle, .submitting: return .secondary
        }
    }
}
