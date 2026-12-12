import SwiftUI
import WhaleReinMobile

struct ComposerOptionsBar: View {
    let bridge: AppStateBridge
    let open: () -> Void

    private var effective: EffectiveModelView? {
        bridge.sessionManagement?.picker?.effective
    }
    private var sessionChoice: AppModelChoiceView? {
        guard let model = bridge.sessionManagement?.sessionModel else { return nil }
        return model.next ?? model.pending ?? model.lastUsed ?? model.defaultSelection
    }
    private var modelLabel: String {
        effective?.modelName ?? effective?.model ?? sessionChoice?.model ?? L10nKey.modelTitle.string
    }
    private var effortLabel: String? {
        effective?.effortName ?? effective?.effort ?? sessionChoice?.effort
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
        let canSelect = bridge.conversation?.composer.canSelectModel == true
        return HStack {
            Button(action: open) {
                HStack(spacing: 5) {
                    Text(verbatim: modelLabel)
                        .lineLimit(1)
                    if let effort = effortLabel, !effort.isEmpty {
                        Text(verbatim: "·")
                            .foregroundStyle(.tertiary)
                        Text(verbatim: effort)
                            .foregroundStyle(.secondary)
                    }
                    Image(systemName: "chevron.up.chevron.down")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                }
                .font(.caption.weight(.medium))
                .foregroundStyle(.primary)
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .liquidGlass(in: Capsule())
            }
            .buttonStyle(.plain)
            .disabled(!canSelect)
            .opacity(canSelect ? 1 : 0.55)
            .accessibilityIdentifier("composer.model")
            Spacer(minLength: 0)
        }
        .padding(.vertical, 2)
    }
}

struct ComposerOptionsView: View {
    @Environment(\.dismiss) private var dismiss
    let bridge: AppStateBridge
    let hostId: String
    let sessionId: String

    private var management: SessionManagementSnapshot? { bridge.sessionManagement }
    private var catalog: AppModelCatalogView? { management?.catalog }
    private var effective: EffectiveModelView? { management?.picker?.effective }
    private var isModelLoading: Bool {
        management?.catalogStatus == .loading || management?.sessionModelStatus == .loading
    }
    private var isSubmitting: Bool { management?.selection.status == .submitting }

    private var selectedModel: AppModelEntryView? {
        guard let effective else { return nil }
        return catalog?.providers.first { $0.id == effective.provider }?
            .models.first { $0.id == effective.model }
    }

    var body: some View {
        NavigationStack {
            List {
                modelSection
                effortSection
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
                if catalog == nil {
                    await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId)
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }

    private var modelSection: some View {
        Section {
            if isModelLoading && catalog == nil {
                ProgressView()
            } else if let catalog {
                ForEach(catalog.providers) { provider in
                    ForEach(provider.models) { model in
                        let isSelected = effective?.provider == provider.id && effective?.model == model.id
                        Button {
                            select(provider: provider.id, model: model.id, effort: model.defaultEffort)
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
                                        .fontWeight(.semibold)
                                        .foregroundStyle(.tint)
                                        .accessibilityHidden(true)
                                }
                            }
                        }
                        .disabled(isModelLoading || isSubmitting)
                        .accessibilityLabel(Text("\(provider.name), \(model.name)"))
                        .accessibilityAddTraits(isSelected ? .isSelected : [])
                        .accessibilityIdentifier("composer.model.\(provider.id).\(model.id)")
                    }
                }
                if !catalog.complete {
                    Text(L10nKey.modelPartial.key).foregroundStyle(.secondary)
                }
            } else {
                let errorKey = management?.catalogError.map {
                    L10nKey.errorKey(for: AppStateBridge.appErrorCode($0.code))
                } ?? .modelUnavailable
                Text(errorKey.string)
                    .foregroundStyle(.secondary)
                Button(L10nKey.modelReload.key) { reload() }
            }
        } header: {
            Text(L10nKey.modelTitle.key)
        } footer: {
            Text(L10nKey.modelDefaultEffectDisclosure.key)
        }
    }

    private var effortSection: some View {
        Section("composer.reasoning") {
            if let effective, let model = selectedModel, !model.efforts.isEmpty {
                ForEach(model.efforts) { effort in
                    Button {
                        select(provider: effective.provider, model: effective.model, effort: effort.id)
                    } label: {
                        HStack {
                            Text(verbatim: effort.name)
                                .foregroundStyle(.primary)
                            Spacer()
                            if effective.effort == effort.id {
                                Image(systemName: "checkmark")
                                    .fontWeight(.semibold)
                                    .foregroundStyle(.tint)
                                    .accessibilityHidden(true)
                            }
                        }
                    }
                    .disabled(isModelLoading || isSubmitting)
                    .accessibilityAddTraits(effective.effort == effort.id ? .isSelected : [])
                    .accessibilityIdentifier("composer.effort.\(effort.id)")
                }
                Button {
                    select(provider: effective.provider, model: effective.model, effort: nil)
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
                        if effective.effort == nil {
                            Image(systemName: "checkmark")
                                .fontWeight(.semibold)
                                .foregroundStyle(.tint)
                                .accessibilityHidden(true)
                        }
                    }
                }
                .disabled(isModelLoading || isSubmitting)
                .accessibilityAddTraits(effective.effort == nil ? .isSelected : [])
            } else {
                Text("composer.reasoningUnavailable").foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder
    private var selectionStatus: some View {
        if let selection = management?.selection {
            switch selection.status {
            case .idle:
                EmptyView()
            case .submitting:
                ProgressView()
            case .failed:
                if management?.picker?.stale == true {
                    Section {
                        Text(L10nKey.modelStale.key)
                        Button(L10nKey.modelReload.key) { reload() }
                    }
                } else if let error = selection.error {
                    Text(L10nKey.errorKey(for: AppStateBridge.appErrorCode(error.code)).key)
                        .foregroundStyle(.red)
                }
            case .confirmed, .uncertain:
                let unconfirmedDefault = selection.defaultPersistence != nil && !selection.defaultPersistenceConfirmed
                if selection.status == .uncertain || unconfirmedDefault {
                    Section {
                        if selection.status == .uncertain {
                            MutationReceiptView(status: selection.status, operationId: selection.command?.commandId)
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

    private func reload() {
        Task { await bridge.loadSessionModel(hostId: hostId, sessionId: sessionId, forceCatalog: true) }
    }
}
