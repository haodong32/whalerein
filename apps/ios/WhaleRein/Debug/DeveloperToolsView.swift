#if DEBUG
import SwiftUI

struct FixtureRestorationNotice: ViewModifier {
    let runtime: AppRuntime

    func body(content: Content) -> some View {
        content.alert(Text(DeveloperText.restorationChanged), isPresented: Bindable(runtime).showsRestorationNotice) {
            Button(L10n.commonDone.key, role: .cancel) { }
        } message: {
            switch runtime.restorationNotice {
            case .hostUnavailable: Text(DeveloperText.previousHostUnavailable)
            case .sessionUnavailable: Text(DeveloperText.previousSessionUnavailable)
            case nil: EmptyView()
            }
        }
    }
}

struct DeveloperToolsView: View {
    @Environment(\.dismiss) private var dismiss
    let runtime: AppRuntime
    let serviceSelection: ServiceSelectionContext
    @State private var showsGallery = false
    @State private var showsDiagnostics = false
    @State private var confirmsReset = false
    @State private var resetFailed = false

    var body: some View {
        let owner = runtime.legacy
        let generation = owner.activationGeneration
        return NavigationStack {
            Form {
                Section {
                    LabeledContent(
                        DeveloperText.build,
                        value: DeveloperText.buildLabel(
                            staging: runtime.legacy.options.staging
                                || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true
                        )
                    )
                }
                DeveloperEnvironmentSection(runtime: runtime, serviceSelection: serviceSelection, owner: owner)
                Section {
                    Toggle(DeveloperText.hideStatusBars, isOn: Bindable(runtime).hidesDeveloperStatus)
                        .accessibilityIdentifier("developer.hideStatusBars")
                } footer: {
                    Text(DeveloperText.hideStatusBarsHelp)
                }
                Section {
                    Button {
                        showsGallery = true
                    } label: {
                        Label("State Gallery", systemImage: "square.grid.2x2")
                    }
                    .disabled(runtime.isTransitioning)
                    .accessibilityIdentifier("developer.gallery")
                    Button {
                        showsDiagnostics = true
                    } label: {
                        Label(L10n.diagnosticsTitle.key, systemImage: "stethoscope")
                    }
                }
                if runtime.environment.usesFixtures {
                    Section(DeveloperText.fixtureData) {
                        Button(DeveloperText.resetFixture, role: .destructive) {
                            confirmsReset = true
                        }
                        .disabled(runtime.isTransitioning)
                        .accessibilityIdentifier("developer.resetFixture")
                    }
                }
                DeveloperInformationSection(runtime: runtime)
            }
            .navigationTitle(Text(DeveloperText.title))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) { dismiss() }
                }
            }
            .sheet(isPresented: $showsGallery) {
                StateGalleryView()
                    .modifier(RuntimeContextMarker(
                        environment: runtime.legacy.activeInstance?.environment,
                        isFixture: runtime.environment.usesFixtures,
                        hidesDeveloperStatus: runtime.hidesDeveloperStatus
                    ))
            }
            .sheet(isPresented: $showsDiagnostics) {
                DiagnosticsView(model: runtime.legacy.diagnostics)
                    .modifier(RuntimeContextMarker(
                        environment: runtime.legacy.activeInstance?.environment,
                        isFixture: runtime.environment.usesFixtures,
                        hidesDeveloperStatus: runtime.hidesDeveloperStatus
                    ))
            }
            .confirmationDialog(Text(DeveloperText.resetFixtureConfirm), isPresented: $confirmsReset) {
                Button(DeveloperText.resetFixture, role: .destructive) {
                    let scenario = runtime.environment.scenario
                    Task { resetFailed = !(await runtime.apply(scenario, for: owner, generation: generation)) }
                }
                .accessibilityIdentifier("developer.resetFixture.confirm")
                Button(L10n.commonCancel.key, role: .cancel) { }
            }
            .alert(Text(DeveloperText.fixtureError), isPresented: $resetFailed) {
                Button(L10n.commonDone.key, role: .cancel) { }
            }
        }
    }
}

struct DeveloperEnvironmentSection: View {
    let runtime: AppRuntime
    let serviceSelection: ServiceSelectionContext
    let owner: AppShellModel
    var reopenAfterExit = true
    @State private var configurationRetryFailed = false

    var body: some View {
        let generation = owner.activationGeneration
        return Section(DeveloperText.environment) {
            if runtime.environment.usesFixtures {
                Text(DeveloperText.fixture)
                if runtime.isRestoringLive {
                    ProgressView(DeveloperText.restoringLive)
                }
                Button(DeveloperText.exitFixture) {
                    Task { await runtime.exitFixture(for: owner, generation: generation) }
                }
                .disabled(runtime.isTransitioning)
                .accessibilityIdentifier("developer.tools.exitFixture")
                Button(DeveloperText.switchEnvironment) {
                    Task { await runtime.exitFixture(for: owner, generation: generation, openDeveloperTools: reopenAfterExit) }
                }
                .disabled(runtime.isTransitioning)
                .accessibilityIdentifier("developer.tools.switchEnvironment")
            } else if serviceSelection.configuration != nil {
                ServiceSelectionView(showsDeveloperOptions: true, context: serviceSelection)
                    .disabled(runtime.isTransitioning)
                if runtime.isTransitioning { ProgressView() }
            } else {
                Text(DeveloperText.configurationUnavailable).foregroundStyle(.secondary)
                Button(L10n.commonRetry.key) {
                    Task { configurationRetryFailed = !(await runtime.retryConfiguration(for: owner, generation: generation)) }
                }
                .disabled(runtime.isTransitioning)
                if runtime.isTransitioning { ProgressView() }
                if configurationRetryFailed {
                    Text(DeveloperText.configurationUnavailable).foregroundStyle(.red)
                }
            }
        }
    }
}

struct DeveloperInformationSection: View {
    let runtime: AppRuntime

    var body: some View {
        Section(DeveloperText.information) {
            LabeledContent(L10n.settingsCoreRevision.key) {
                Text(verbatim: runtime.legacy.settings.coreRevision)
                    .font(.footnote.monospaced())
                    .accessibilityIdentifier("settings.coreRevision")
            }
            LabeledContent(L10n.settingsStorage.key) {
                Text(verbatim: runtime.legacy.dataDirectory.path)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .accessibilityIdentifier("settings.dataPath")
            }
        }
    }
}
#endif
