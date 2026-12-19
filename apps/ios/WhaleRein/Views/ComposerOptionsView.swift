// One model picker for the whole app: reasoning effort first, then the adaptive
// provider-grouped model list rendered straight from Core's projection.

import SwiftUI
import WhaleReinMobile

enum ComposerOptionsSource {
    case active
    case inspection
}

struct ComposerOptionsView: View {
    @Environment(\.dismiss) private var dismiss
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String
    let source: ComposerOptionsSource

    struct Projection {
        let picker: ModelPickerView?
        let effectiveModel: EffectiveModelView?
        let catalogStatus: LoadStatus
        let catalogError: AppError?
        let sessionModelStatus: LoadStatus
        let selection: ModelSelectionView
    }

    var management: Projection? {
        switch source {
        case .active:
            guard let snapshot = bridge.sessionManagement,
                  snapshot.session?.hostId == hostId,
                  snapshot.session?.sessionId == sessionId
            else { return nil }
            return Projection(
                picker: snapshot.picker,
                effectiveModel: snapshot.effectiveModel,
                catalogStatus: snapshot.catalogStatus,
                catalogError: snapshot.catalogError,
                sessionModelStatus: snapshot.sessionModelStatus,
                selection: snapshot.selection
            )
        case .inspection:
            guard let inspection = bridge.inspection(for: hostId, sessionId: sessionId) else {
                return nil
            }
            return Projection(
                picker: inspection.picker,
                effectiveModel: inspection.effectiveModel,
                catalogStatus: inspection.catalogStatus,
                catalogError: inspection.catalogError,
                sessionModelStatus: inspection.sessionModelStatus,
                selection: inspection.selection
            )
        }
    }
    var picker: ModelPickerView? { management?.picker }
    private var effective: EffectiveModelView? { picker?.effective ?? management?.effectiveModel }
    var isModelLoading: Bool {
        management?.catalogStatus == .loading || management?.sessionModelStatus == .loading
    }
    var isSubmitting: Bool { management?.selection.status == .submitting }

    /// The catalog row backing the effective model, used for its effort list.
    private var effectiveRow: ModelPickerModelView? {
        guard let effective else { return nil }
        return picker?.groups
            .flatMap(\.models)
            .first { $0.provider == effective.provider && $0.model == effective.model }
    }

    var body: some View {
        NavigationStack {
            List {
                effortSection
                modelSections
                selectionStatus
            }
            .listStyle(.insetGrouped)
            .navigationTitle(Text("composer.sessionOptions"))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                }
            }
            .task(id: "\(hostId)/\(sessionId)") {
                await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    // MARK: - Reasoning effort (top)

    @ViewBuilder
    private var effortSection: some View {
        if let effective, let model = effectiveRow {
            // Models without an effort catalog have nothing to choose; an
            // isolated "Default effort" row would be misleading.
            if !model.efforts.isEmpty {
                Section {
                    ForEach(model.efforts) { effort in
                        effortRow(
                            provider: effective.provider,
                            model: effective.model,
                            effortId: effort.id,
                            label: effort.name,
                            selected: effective.effort == effort.id
                        )
                    }
                    effortRow(
                        provider: effective.provider,
                        model: effective.model,
                        effortId: nil,
                        label: defaultEffortLabel(model),
                        selected: effective.effort == nil
                    )
                } header: {
                    Text("composer.reasoning")
                } footer: {
                    if let note = picker?.defaultNote {
                        Text(verbatim: note)
                    }
                }
            }
        } else {
            Section {
                Text("composer.reasoningUnavailable")
                    .foregroundStyle(.secondary)
            } header: {
                Text("composer.reasoning")
            }
        }
    }

    private func defaultEffortLabel(_ model: ModelPickerModelView) -> String {
        guard let name = model.efforts.first(where: { $0.id == model.defaultEffort })?.name else {
            return L10nKey.modelDefaultEffort.string
        }
        return "\(L10nKey.modelDefaultEffort.string) (\(name))"
    }

    private func effortRow(
        provider: String,
        model: String,
        effortId: String?,
        label: String,
        selected: Bool
    ) -> some View {
        Button {
            select(provider: provider, model: model, effort: effortId)
        } label: {
            HStack {
                Text(verbatim: label)
                    .foregroundStyle(.primary)
                Spacer()
                if selected {
                    Image(systemName: "checkmark")
                        .fontWeight(.semibold)
                        .foregroundStyle(.tint)
                        .accessibilityHidden(true)
                }
            }
            .contentShape(Rectangle())
        }
        .disabled(isModelLoading || isSubmitting)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .accessibilityIdentifier("composer.effort.\(effortId ?? "default")")
    }

    // MARK: - Selection lifecycle

    @ViewBuilder
    private var selectionStatus: some View {
        if let selection = management?.selection {
            switch selection.status {
            case .idle:
                EmptyView()
            case .submitting:
                Section {
                    ProgressView()
                }
            case .failed:
                // A stale catalog is rendered once by `modelSections`; here
                // only the non-stale selection error is surfaced.
                if picker?.stale != true, let error = selection.error {
                    Section {
                        Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                            .foregroundStyle(.red)
                    }
                }
            case .confirmed, .uncertain:
                let unconfirmedDefault = selection.defaultPersistence != nil
                    && !selection.defaultPersistenceConfirmed
                if selection.status == .uncertain || unconfirmedDefault {
                    Section {
                        if selection.status == .uncertain {
                            MutationReceiptView(
                                status: selection.status,
                                operationId: selection.command?.commandId
                            )
                        }
                        if unconfirmedDefault {
                            Text(L10nKey.modelDefaultUnconfirmed.key)
                                .foregroundStyle(.orange)
                        }
                    }
                    .foregroundStyle(.secondary)
                }
            }
        }
    }

    func select(provider: String, model: String, effort: String?) {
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

    func reload() {
        Task { await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, forceCatalog: true) }
    }
}
