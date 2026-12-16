// Scoped mutation receipts and the per-session model section.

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

// MARK: - Model picker

struct SessionModelSection: View {
    let hostId: String
    let sessionId: String
    let supported: Bool
    let bridge: AppStateBridge

    private var management: SessionManagementSnapshot? {
        guard let snapshot = bridge.sessionManagement,
              snapshot.session?.hostId == hostId,
              snapshot.session?.sessionId == sessionId
        else { return nil }
        return snapshot
    }
    private var isModelLoading: Bool {
        management?.catalogStatus == .loading || management?.sessionModelStatus == .loading
    }

    var body: some View {
        Section {
            if !supported {
                Label(L10nKey.modelUnavailable.string, systemImage: "questionmark.circle")
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("model.unsupported")
            } else if isModelLoading && management?.catalog == nil {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("model.loading")
            } else {
                recordedChoiceRows
                catalogRows
                selectionRows
            }
        } header: {
            Text(L10nKey.modelTitle.string)
        }
        .task(id: "\(hostId)/\(sessionId)") {
            guard supported else { return }
            await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
        }
    }

    @ViewBuilder
    private var recordedChoiceRows: some View {
        if let sessionModel = management?.sessionModel {
            LabeledContent(L10nKey.modelNext.key) {
                Text(verbatim: choiceLabel(sessionModel.next))
                    .accessibilityIdentifier("model.next")
            }
            LabeledContent(L10nKey.modelLastUsed.key) {
                Text(verbatim: choiceLabel(sessionModel.lastUsed))
                    .accessibilityIdentifier("model.lastUsed")
            }
            LabeledContent(L10nKey.modelSourceDefault.key) {
                HStack(spacing: 6) {
                    Text(verbatim: choiceLabel(sessionModel.defaultSelection))
                    if sessionModel.defaultIsFallback {
                        Text(L10nKey.modelFallback.string)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .accessibilityIdentifier("model.fallback")
                    }
                }
            }
            if !sessionModel.pendingKnown {
                Text(L10nKey.modelPendingUnknown.string)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("model.pendingUnknown")
            }
        }
        if let error = management?.sessionModelError {
            Text(L10nKey.modelSessionUnavailable.string)
                .font(.caption)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("model.sessionUnavailable")
            Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
    }

    @ViewBuilder
    private var catalogRows: some View {
        if let catalog = management?.catalog {
            Text(L10nKey.modelDefaultEffectDisclosure.string)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("model.disclosure")

            ForEach(catalog.providers) { provider in
                ForEach(provider.models) { model in
                    modelMenu(provider: provider, model: model)
                }
            }

            if !catalog.complete {
                Text(L10nKey.modelPartial.string)
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .accessibilityIdentifier("model.partial")
                ForEach(catalog.failures) { failure in
                    Text(verbatim: "\(failure.name): \(failure.code)")
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                }
            }
        } else if let error = management?.catalogError {
            let code = AppStateBridge.appErrorCode(error.code)
            Text(
                code == .unsupportedCapability
                    ? L10nKey.modelUnavailable.string
                    : L10nKey.errorKey(for: code).string
            )
            .font(.callout)
            .foregroundStyle(.secondary)
            .accessibilityIdentifier("model.unavailable")
            Button(L10nKey.modelReload.key) {
                Task { await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, forceCatalog: true) }
            }
            .accessibilityIdentifier("model.reload")
        }
    }

    @ViewBuilder
    private var selectionRows: some View {
        if let selection = management?.selection {
            switch selection.status {
            case .idle:
                EmptyView()
            case .submitting:
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("model.submitting")
            case .failed:
                if management?.picker?.stale == true {
                    Text(L10nKey.modelStale.string)
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("model.stale")
                    Button(L10nKey.modelReload.key) {
                        Task { await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, forceCatalog: true) }
                    }
                    .accessibilityIdentifier("model.reloadStale")
                } else if let error = selection.error {
                    Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                        .font(.callout)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("model.selectionFailed")
                }
            case .confirmed, .uncertain:
                MutationReceiptView(
                    status: selection.status,
                    operationId: selection.command?.commandId
                )
                Text(
                    selection.status == .confirmed
                        ? L10nKey.modelSessionAccepted.string
                        : L10nKey.modelSessionRejected.string
                )
                .font(.callout)
                .accessibilityIdentifier("model.sessionAccepted")
                if selection.defaultPersistence != nil && !selection.defaultPersistenceConfirmed {
                    Text(L10nKey.modelDefaultUnconfirmed.string)
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .accessibilityIdentifier("model.defaultUnconfirmed")
                }
            }
        }
    }

    private func modelMenu(provider: AppModelProviderView, model: AppModelEntryView) -> some View {
        Menu {
            ForEach(model.efforts) { effort in
                Button(effort.name) {
                    select(provider: provider.id, model: model.id, effort: effort.id)
                }
            }
            Button(L10nKey.modelDefaultEffort.string) {
                select(provider: provider.id, model: model.id, effort: nil)
            }
        } label: {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: "\(provider.name) · \(model.name)")
                        .foregroundStyle(.primary)
                    if !model.efforts.isEmpty {
                        Text(verbatim: model.efforts.map(\.name).joined(separator: ", "))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                if let next = management?.sessionModel?.next,
                   next.provider == provider.id, next.model == model.id {
                    Image(systemName: "checkmark")
                        .foregroundStyle(.tint)
                        .accessibilityHidden(true)
                }
            }
            .contentShape(Rectangle())
        }
        .disabled(isModelLoading)
        .accessibilityIdentifier("model.row.\(provider.id).\(model.id)")
    }

    private func select(provider: String, model: String, effort: String?) {
        Task {
            await bridge.selectModel(
                hostId: hostId,
                sessionId: sessionId,
                provider: provider,
                model: model,
                effort: effort
            )
        }
    }

    private func choiceLabel(_ choice: AppModelChoiceView?) -> String {
        guard let choice else { return L10nKey.commonUnknown.string }
        if let effort = choice.effort {
            return "\(choice.provider)/\(choice.model) (\(effort))"
        }
        return "\(choice.provider)/\(choice.model)"
    }
}
