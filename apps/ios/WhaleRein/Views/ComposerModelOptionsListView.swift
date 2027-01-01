// Adaptive provider-grouped model list for the shared composer options sheet.
//
// A separate view type (not an extension of `ComposerOptionsView`) so the sheet
// and its model rows each stay inside one file budget. The list renders Core's
// model-picker projection and forwards one selection intent.

import SwiftUI
import WhaleReinMobile

struct ComposerModelOptionsListView: View {
    let picker: ModelPickerView?
    let catalogError: AppError?
    let isModelLoading: Bool
    let isSubmitting: Bool
    let pendingSelectionId: String?
    let onSelect: (_ provider: String, _ model: String, _ selectionId: String) -> Void
    let onReload: () -> Void

    @ViewBuilder
    var body: some View {
        if isModelLoading && picker == nil {
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("composer.model.loading")
            }
        } else if let picker {
            let failuresFirst = ComposerModelOptionsPresentation.showsFailuresBeforeGroups(
                failureCount: picker.failures.count
            )
            if failuresFirst, !picker.failures.isEmpty {
                failureSection(picker.failures)
            }
            if !picker.groups.isEmpty {
                if picker.showGroups {
                    let lastGroupId = picker.groups.last?.id
                    ForEach(picker.groups, id: \.id) { group in
                        Section {
                            ForEach(group.models, id: \.self) { model in
                                modelRow(model)
                            }
                        } header: {
                            Text(verbatim: group.name)
                        } footer: {
                            if group.id == lastGroupId {
                                Text(L10nKey.modelDefaultEffectDisclosure.key)
                            }
                        }
                    }
                } else if let group = picker.groups.first {
                    Section {
                        ForEach(group.models, id: \.self) { model in
                            modelRow(model)
                        }
                    } header: {
                        Text(L10nKey.modelTitle.key)
                    } footer: {
                        Text(L10nKey.modelDefaultEffectDisclosure.key)
                    }
                }
            } else if picker.failures.isEmpty {
                Section {
                    Text(L10nKey.modelUnavailable.key)
                        .foregroundStyle(.secondary)
                    Button(L10nKey.modelReload.key) { onReload() }
                        .accessibilityIdentifier("composer.model.reloadEmpty")
                }
            }
            if !failuresFirst, !picker.failures.isEmpty {
                failureSection(picker.failures)
            }
            if picker.stale {
                Section {
                    Text(L10nKey.modelStale.string)
                        .foregroundStyle(.orange)
                    Button(L10nKey.modelReload.key) { onReload() }
                        .accessibilityIdentifier("composer.model.reloadStale")
                }
                .accessibilityIdentifier("composer.model.stale")
            }
        } else if let error = catalogError {
            Section {
                Text(
                    error.code == .unsupported
                        ? L10nKey.modelUnavailable.string
                        : error.code.errorKey.string
                )
                .foregroundStyle(.secondary)
                Button(L10nKey.modelReload.key) { onReload() }
                    .accessibilityIdentifier("composer.model.reloadError")
            }
        } else {
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
            }
        }
    }

    private func modelRow(_ model: ModelPickerModelView) -> some View {
        let rowId = "model.\(model.provider).\(model.model)"
        return Button {
            guard !model.isEffective else { return }
            onSelect(model.provider, model.model, rowId)
        } label: {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: model.modelName)
                        .foregroundStyle(.primary)
                    if model.disambiguateProvider {
                        Text(verbatim: model.providerName)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                if isSubmitting && pendingSelectionId == rowId {
                    ProgressView()
                        .controlSize(.small)
                } else if model.isEffective {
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
        .accessibilityLabel(Text(
            model.disambiguateProvider
                ? "\(model.providerName), \(model.modelName)"
                : model.modelName
        ))
        .accessibilityAddTraits(model.isEffective ? .isSelected : [])
        .accessibilityIdentifier("composer.model.\(model.provider).\(model.model)")
    }

    private func failureSection(_ failures: [AppModelProviderFailureView]) -> some View {
        Section {
            ForEach(failures) { failure in
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                        .accessibilityHidden(true)
                    Text(verbatim: String(format: L10nKey.modelProviderFailed.string, failure.name))
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .accessibilityIdentifier("composer.model.failed.\(failure.id)")
            }
            Button(L10nKey.modelReload.key) { onReload() }
                .accessibilityIdentifier("composer.model.reload")
        } header: {
            Text(L10nKey.modelPartial.key)
        }
    }
}
