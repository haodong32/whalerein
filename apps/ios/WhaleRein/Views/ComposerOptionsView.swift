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
    @State var pendingSelectionId: String?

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
        guard let management else { return false }
        let hasContent = management.picker.map { !$0.groups.isEmpty || !$0.failures.isEmpty } ?? false
        return ComposerModelOptionsPresentation.isModelLoading(
            hasContent: hasContent,
            isCatalogLoading: management.catalogStatus == .loading,
            isSessionModelLoading: management.sessionModelStatus == .loading
        )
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
                ComposerModelOptionsListView(
                    picker: picker,
                    catalogError: management?.catalogError,
                    isModelLoading: isModelLoading,
                    isSubmitting: isSubmitting,
                    pendingSelectionId: pendingSelectionId,
                    onSelect: { provider, model, selectionId in
                        select(provider: provider, model: model, effort: nil, selectionId: selectionId)
                    },
                    onReload: reload
                )
                selectionStatus
            }
            .listStyle(.insetGrouped)
            .navigationTitle(Text("composer.sessionOptions"))
            .inlineNavigationTitle()
            .toolbar {
                if isSubmitting && pendingSelectionId == nil {
                    ToolbarItem(placement: .topBarLeading) {
                        ProgressView()
                            .controlSize(.small)
                            .accessibilityIdentifier("composer.options.submitting")
                    }
                }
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
                        let isDefault = !model.defaultEffort.isEmpty && effort.id == model.defaultEffort
                        let isSelected = effective.effort == effort.id
                            || (effective.effort == nil && isDefault)
                        effortRow(
                            provider: effective.provider,
                            model: effective.model,
                            effortId: isDefault ? nil : effort.id,
                            rowId: "effort.\(effort.id)",
                            label: effort.name,
                            isDefault: isDefault,
                            selected: isSelected
                        )
                    }
                } header: {
                    Text("composer.reasoning")
                } footer: {
                    if let note = picker?.defaultNote {
                        Text(verbatim: note)
                    }
                }
            }
        } else if !(isModelLoading || (picker == nil && management?.catalogError == nil)) {
            Section {
                Text("composer.reasoningUnavailable")
                    .foregroundStyle(.secondary)
            } header: {
                Text("composer.reasoning")
            }
        }
    }

    private func effortRow(
        provider: String,
        model: String,
        effortId: String?,
        rowId: String,
        label: String,
        isDefault: Bool,
        selected: Bool
    ) -> some View {
        Button {
            guard !selected else { return }
            select(provider: provider, model: model, effort: effortId, selectionId: rowId)
        } label: {
            HStack(spacing: 8) {
                Text(verbatim: label)
                    .foregroundStyle(.primary)
                if isDefault {
                    Text(L10nKey.settingsDefaultCurrent.key)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if isSubmitting && pendingSelectionId == rowId {
                    ProgressView()
                        .controlSize(.small)
                } else if selected {
                    Image(systemName: "checkmark")
                        .fontWeight(.semibold)
                        .foregroundStyle(Color.accentColor)
                        .accessibilityHidden(true)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(isModelLoading || isSubmitting)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .accessibilityIdentifier("composer.effort.\(effortId ?? "default")")
    }

    // MARK: - Selection lifecycle

    @ViewBuilder
    private var selectionStatus: some View {
        if let selection = management?.selection {
            switch selection.status {
            case .idle, .submitting:
                EmptyView()
            case .failed:
                // A stale catalog is rendered once by `modelSections`; here
                // only the non-stale selection error is surfaced.
                if picker?.stale != true, let error = selection.error {
                    Section {
                        Text(error.code.errorKey.key)
                            .foregroundStyle(.red)
                    }
                }
            case .confirmed, .uncertain:
                // DSH always reports `default_persistence = "unconfirmed"` on
                // successful session model updates; the model section footer
                // already discloses that behavior, so only true uncertainty or
                // explicit persistence failures surface an alert card here.
                let defaultFailed = selection.defaultPersistence == "failed"
                if selection.status == .uncertain || defaultFailed {
                    Section {
                        if selection.status == .uncertain {
                            MutationReceiptView(
                                status: selection.status,
                                operationId: selection.command?.commandId
                            )
                        }
                        if defaultFailed {
                            Text(L10nKey.modelDefaultUnconfirmed.key)
                                .foregroundStyle(.orange)
                        }
                    }
                    .foregroundStyle(.secondary)
                }
            }
        }
    }

    func select(provider: String, model: String, effort: String?, selectionId: String) {
        pendingSelectionId = selectionId
        Task {
            defer { pendingSelectionId = nil }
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
