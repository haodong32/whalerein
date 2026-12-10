import SwiftUI

struct ComposerOptionsBar: View {
    let management: SessionManagementModel
    let open: () -> Void

    private var choice: ModelChoice? { management.sessionModel?.effectiveChoice }
    private var entry: ModelEntry? {
        guard let choice else { return nil }
        return management.catalog?.providers.first { $0.id == choice.provider }?
            .models.first { $0.id == choice.model }
    }

    @ViewBuilder
    var body: some View {
        #if compiler(>=6.2)
        if #available(iOS 26.0, *) {
            GlassEffectContainer(spacing: 6) {
                optionsScroll
            }
        } else {
            optionsScroll
        }
        #else
        optionsScroll
        #endif
    }

    private var optionsScroll: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                Spacer(minLength: 0)
                bubble(entry?.name ?? choice?.model ?? L10nKey.modelTitle.string)
                    .accessibilityIdentifier("composer.model")
                bubble(choice.flatMap { entry?.resolvedEffortName(for: $0) ?? $0.effort }
                    ?? L10nKey.commonUnknown.string)
                    .accessibilityIdentifier("composer.reasoning")
            }
            .frame(maxWidth: .infinity, alignment: .trailing)
            .padding(.vertical, 6)
        }
        .scrollClipDisabled()
        .defaultScrollAnchor(.trailing)
    }

    private func bubble(_ value: String) -> some View {
        Button(action: open) {
            Text(verbatim: value)
                .font(.caption.weight(.medium))
                .foregroundStyle(Color(uiColor: .label))
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .liquidGlass(in: Capsule())
        }
        .buttonStyle(.plain)
    }
}

struct ComposerOptionsView: View {
    @Environment(\.dismiss) private var dismiss
    let management: SessionManagementModel
    let hostId: String
    let sessionId: String

    private var selectedChoice: ModelChoice? { management.sessionModel?.effectiveChoice }
    private var selectedModel: ModelEntry? {
        guard let choice = selectedChoice else { return nil }
        return management.catalog?.providers.first { $0.id == choice.provider }?
            .models.first { $0.id == choice.model }
    }

    var body: some View {
        NavigationStack {
            List {
                modelSection
                effortSection
                selectionStatus
            }
            .navigationTitle(Text("composer.sessionOptions"))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10nKey.commonDone.key) { dismiss() }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private var modelSection: some View {
        Section {
            if management.isModelLoading && management.catalog == nil {
                ProgressView()
            } else if let catalog = management.catalog {
                ForEach(catalog.providers) { provider in
                    ForEach(provider.models) { model in
                        let isSelected = selectedChoice?.provider == provider.id && selectedChoice?.model == model.id
                        Button {
                            select(model.defaultChoice(in: provider))
                        } label: {
                            HStack {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(verbatim: model.name)
                                        .foregroundStyle(.primary)
                                    if catalog.providers.filter({ candidate in
                                        candidate.models.contains { $0.name == model.name }
                                    }).count > 1 {
                                        Text(verbatim: provider.name)
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                    }
                                }
                                Spacer()
                                if isSelected {
                                    Image(systemName: "checkmark")
                                        .foregroundStyle(Color(uiColor: .label))
                                        .accessibilityHidden(true)
                                }
                            }
                        }
                        .tint(Color(uiColor: .label))
                        .disabled(management.isModelLoading || isSubmitting)
                        .accessibilityLabel(Text("\(provider.name), \(model.name)"))
                        .accessibilityAddTraits(isSelected ? .isSelected : [])
                        .accessibilityIdentifier("composer.model.\(provider.id).\(model.id)")
                    }
                }
                if !catalog.complete {
                    Text(L10nKey.modelPartial.key).foregroundStyle(.secondary)
                }
            } else {
                Text(management.catalogError.map { L10nKey.errorKey(for: $0).string }
                    ?? L10nKey.modelUnavailable.string)
                    .foregroundStyle(.secondary)
                Button(L10nKey.modelReload.key) { reload() }
            }
        } header: {
            Text(L10nKey.modelTitle.key)
        } footer: {
            Text(management.defaultEffectDisclosureKey.key)
        }
    }

    private var effortSection: some View {
        Section("composer.reasoning") {
            if let choice = selectedChoice, let model = selectedModel, !model.efforts.isEmpty {
                ForEach(model.efforts) { effort in
                    Button {
                        select(ModelChoice(provider: choice.provider, model: choice.model, effort: effort.id))
                    } label: {
                        HStack {
                            Text(verbatim: effort.name)
                                .foregroundStyle(.primary)
                            Spacer()
                            if choice.effort == effort.id {
                                Image(systemName: "checkmark")
                                    .foregroundStyle(Color(uiColor: .label))
                                    .accessibilityHidden(true)
                            }
                        }
                    }
                    .tint(Color(uiColor: .label))
                    .disabled(management.isModelLoading || isSubmitting)
                    .accessibilityAddTraits(choice.effort == effort.id ? .isSelected : [])
                    .accessibilityIdentifier("composer.effort.\(effort.id)")
                }
                Button {
                    select(ModelChoice(provider: choice.provider, model: choice.model, effort: nil))
                } label: {
                    HStack {
                        if let defaultName = model.defaultEffortDisplayName {
                            Text(verbatim: "\(L10nKey.modelDefaultEffort.string) (\(defaultName))")
                                .foregroundStyle(.primary)
                        } else {
                            Text(L10nKey.modelDefaultEffort.key)
                                .foregroundStyle(.primary)
                        }
                        Spacer()
                        if choice.effort == nil {
                            Image(systemName: "checkmark")
                                .foregroundStyle(Color(uiColor: .label))
                                .accessibilityHidden(true)
                        }
                    }
                }
                .tint(Color(uiColor: .label))
                .disabled(management.isModelLoading || isSubmitting)
                .accessibilityAddTraits(choice.effort == nil ? .isSelected : [])
            } else {
                Text("composer.reasoningUnavailable").foregroundStyle(.secondary)
            }
        }
    }

    private var isSubmitting: Bool {
        if case .submitting = management.selectionState { return true }
        return false
    }

    @ViewBuilder
    private var selectionStatus: some View {
        switch management.selectionState {
        case .idle:
            EmptyView()
        case .submitting:
            ProgressView()
        case .stale:
            Section {
                Text(L10nKey.modelStale.key)
                Button(L10nKey.modelReload.key) { reload() }
            }
        case .failed(let code):
            Text(L10nKey.errorKey(for: code).key).foregroundStyle(.red)
        case .result(let outcome):
            if !outcome.sessionAccepted || outcome.defaultPersistenceUnconfirmed || management.modelRefreshError != nil {
                Section {
                    if !outcome.sessionAccepted {
                        MutationReceiptView(receipt: outcome.receipt)
                        Text(L10nKey.modelSessionRejected.key)
                            .foregroundStyle(.red)
                    }
                    if outcome.defaultPersistenceUnconfirmed {
                        Text(L10nKey.modelDefaultUnconfirmed.key)
                            .foregroundStyle(.orange)
                    }
                    if let error = management.modelRefreshError {
                        Text(L10nKey.errorKey(for: error).key)
                            .foregroundStyle(.red)
                    }
                }
                .foregroundStyle(.secondary)
            }
        }
    }

    private func select(_ choice: ModelChoice) {
        Task { await management.selectModel(hostId: hostId, sessionId: sessionId, choice: choice) }
    }

    private func reload() {
        management.clearStaleCatalog()
        Task { await management.loadModel(hostId: hostId, sessionId: sessionId) }
    }
}
