// Settings retained-operation list. Manual query and recovery stay explicit;
// automatic foreground refresh never appears here as a mutation.

import SwiftUI
import WhaleReinMobile

struct SettingsOperationsView: View {
    let bridge: AppStateBridge?

    @State private var isLoading = false
    @State private var recoveringOperationId: String?
    @State private var readingOperationId: String?
    @State private var errorKey: L10nKey?

    private var operations: [AppRetainedOperation] {
        (bridge?.shell?.pendingOperations ?? [])
            .sorted { $0.operationId < $1.operationId }
    }

    var body: some View {
        Section(L10n.settingsOperations.key) {
            if let bridge {
                if operations.isEmpty {
                    Text(L10n.settingsOperationsEmpty.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("settings.operationsEmpty")
                } else {
                    ForEach(operations, id: \.operationId) { operation in
                        row(operation, bridge: bridge)
                    }
                }
                Button {
                    Task { await load(bridge) }
                } label: {
                    Label(L10n.settingsOperationsRefresh.key, systemImage: "arrow.clockwise")
                }
                .disabled(isLoading)
                .accessibilityIdentifier("settings.operationsRefresh")

                if isLoading {
                    ProgressView()
                }
                if let errorKey {
                    Text(errorKey.key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("settings.operationsError")
                }
            } else {
                Text(L10n.settingsOperationsUnavailable.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("settings.operationsUnavailable")
            }
        }
        .task {
            if let bridge {
                await load(bridge)
            }
        }
    }

    private func row(
        _ operation: AppRetainedOperation,
        bridge: AppStateBridge
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Text(verbatim: operation.operationId)
                    .font(.caption.monospaced())
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer(minLength: 4)
                Text(verbatim: operation.status)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            HStack(spacing: 6) {
                Text(verbatim: operation.kind)
                if let hostId = operation.hostId, let sessionId = operation.sessionId,
                   !hostId.isEmpty, !sessionId.isEmpty {
                    Text(verbatim: "\(hostId)/\(sessionId)")
                }
            }
            .font(.caption2)
            .foregroundStyle(.secondary)

            if let readError = operation.readError {
                Text(L10n.settingsOperationsReadFailed.key)
                    .font(.caption2)
                    .foregroundStyle(.orange)
                    .accessibilityIdentifier("settings.operation.readError.\(operation.operationId)")
                Text(verbatim: String(describing: readError.code))
                    .font(.caption2.monospaced())
                    .foregroundStyle(.secondary)
            }
            if let content = operation.content {
                let preview = content.blocks.compactMap { block -> String? in
                    if case .text(let text) = block.payload { return text }
                    return nil
                }.joined(separator: "\n")
                if !preview.isEmpty {
                    Text(verbatim: String(preview.prefix(160)))
                        .font(.caption)
                        .lineLimit(2)
                }
            }

            HStack(spacing: 16) {
                Button(L10n.settingsOperationsRecover.key) {
                    Task { await recover(operation, bridge: bridge) }
                }
                .font(.caption)
                .disabled(recoveringOperationId != nil)
                .accessibilityIdentifier("settings.operation.recover.\(operation.operationId)")

                if let reference = confirmedReference(for: operation) {
                    Button(L10n.settingsOperationsRead.key) {
                        Task { await readExactReply(operation.operationId, reference: reference, bridge: bridge) }
                    }
                    .font(.caption)
                    .disabled(readingOperationId != nil)
                    .accessibilityIdentifier("settings.operation.read.\(operation.operationId)")
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("settings.operation.\(operation.operationId)")
    }

    private func confirmedReference(for operation: AppRetainedOperation) -> AppMessageReference? {
        if case .committed(let reference) = operation.reply {
            return reference
        }
        return nil
    }

    private func load(_ bridge: AppStateBridge) async {
        guard !isLoading else { return }
        isLoading = true
        defer { isLoading = false }
        do {
            try await bridge.dispatch(.loadRetainedOperations)
            bridge.refresh(.shell)
            errorKey = nil
        } catch {
            errorKey = AppStateBridge.errorKey(for: error)
        }
    }

    private func recover(_ operation: AppRetainedOperation, bridge: AppStateBridge) async {
        guard recoveringOperationId == nil else { return }
        recoveringOperationId = operation.operationId
        errorKey = nil
        defer { recoveringOperationId = nil }
        do {
            if operation.kind == "send" {
                try await bridge.dispatch(.recoverRetainedSend(operationId: operation.operationId, follow: true))
            } else {
                try await bridge.dispatch(.recoverPendingCommand(operationId: operation.operationId))
            }
            bridge.refresh(.shell)
        } catch {
            errorKey = AppStateBridge.errorKey(for: error)
        }
    }

    private func readExactReply(
        _ operationId: String,
        reference: AppMessageReference,
        bridge: AppStateBridge
    ) async {
        guard readingOperationId == nil else { return }
        readingOperationId = operationId
        errorKey = nil
        defer { readingOperationId = nil }
        do {
            try await bridge.dispatch(.readHistoryMessage(reference: reference))
            bridge.refresh(.shell)
        } catch {
            errorKey = AppStateBridge.errorKey(for: error)
        }
    }
}
