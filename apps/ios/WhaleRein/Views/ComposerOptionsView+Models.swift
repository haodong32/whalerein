// Adaptive provider-grouped model list for the shared options sheet.

import SwiftUI
import WhaleReinMobile

extension ComposerOptionsView {

    @ViewBuilder
    var modelSections: some View {
        if isModelLoading && picker == nil {
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text(L10nKey.commonLoading.key)
                }
                .accessibilityIdentifier("composer.model.loading")
            }
        } else if let picker, !picker.groups.isEmpty {
            if picker.showGroups {
                ForEach(picker.groups, id: \.id) { group in
                    Section {
                        ForEach(group.models, id: \.self) { model in
                            modelRow(model)
                        }
                    } header: {
                        Text(verbatim: group.name)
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
            if !picker.failures.isEmpty {
                failureSection(picker.failures)
            }
            if picker.stale {
                Section {
                    Text(L10nKey.modelStale.string)
                        .foregroundStyle(.orange)
                    Button(L10nKey.modelReload.key) { reload() }
                        .accessibilityIdentifier("composer.model.reloadStale")
                }
                .accessibilityIdentifier("composer.model.stale")
            }
        } else if let error = management?.catalogError {
            Section {
                let code = AppStateBridge.appErrorCode(error.code)
                Text(
                    code == .unsupportedCapability
                        ? L10nKey.modelUnavailable.string
                        : L10nKey.errorKey(for: code).string
                )
                .foregroundStyle(.secondary)
                Button(L10nKey.modelReload.key) { reload() }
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
            select(
                provider: model.provider,
                model: model.model,
                effort: nil,
                selectionId: rowId
            )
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
            Button(L10nKey.modelReload.key) { reload() }
                .accessibilityIdentifier("composer.model.reload")
        } header: {
            Text(L10nKey.modelPartial.key)
        }
    }
}
