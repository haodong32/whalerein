#if ENABLE_DEV_TOOLS
import SwiftUI

struct DeveloperToolsView: View {
    @Environment(\.dismiss) private var dismiss
    let runtime: AppRuntime
    let serviceSelection: ServiceSelectionContext
    var onExitFixture: ((Bool) async -> Void)? = nil
    @State private var showsGallery = false
    @State private var showsMarkdownShowcase = false
    @State private var showsPickerShowcase = false
    @State private var showsDiagnostics = false
    @State private var confirmsReset = false
    @State private var resetFailed = false

    private var stagingBuild: Bool {
        runtime.options.staging
            || Bundle.main.bundleIdentifier?.hasSuffix(".staging") == true
    }

    var body: some View {
        NavigationStack {
            Form {
                DeveloperBuildSection(staging: stagingBuild)
                DeveloperEnvironmentSection(
                    runtime: runtime,
                    serviceSelection: serviceSelection,
                    onExitFixture: onExitFixture
                )
                Section {
                    Toggle(DeveloperText.hideStatusBars, isOn: Bindable(runtime).hidesDeveloperStatus)
                        .accessibilityIdentifier("developer.hideStatusBars")
                } footer: {
                    Text(DeveloperText.hideStatusBarsHelp)
                }
                Section {
                    #if DEBUG
                    Button {
                        showsGallery = true
                    } label: {
                        Label("State Gallery", systemImage: "square.grid.2x2")
                    }
                    .accessibilityIdentifier("developer.gallery")
                    Button {
                        showsMarkdownShowcase = true
                    } label: {
                        Label("StreamMarkdown Showcase", systemImage: "doc.richtext")
                    }
                    .accessibilityIdentifier("developer.markdownShowcase")
                    Button {
                        showsPickerShowcase = true
                    } label: {
                        Label("Picker UI Showcase", systemImage: "paperclip")
                    }
                    .accessibilityIdentifier("developer.pickerShowcase")
                    #endif
                    Button {
                        showsDiagnostics = true
                    } label: {
                        Label(L10n.diagnosticsTitle.key, systemImage: "stethoscope")
                    }
                }
                #if DEBUG
                if runtime.environment.usesFixtures {
                    Section(DeveloperText.fixtureData) {
                        Button(DeveloperText.resetFixture, role: .destructive) {
                            confirmsReset = true
                        }
                        .accessibilityIdentifier("developer.resetFixture")
                    }
                }
                #endif
                DeveloperInformationSection(runtime: runtime)
            }
            .navigationTitle(Text(DeveloperText.title))
            .inlineNavigationTitle()
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.commonDone.key) { dismiss() }
                }
            }
            .sheet(isPresented: $showsDiagnostics) {
                DiagnosticsView(model: runtime.diagnostics)
                    .modifier(RuntimeContextMarker(
                        environment: runtime.activeInstance?.environment,
                        isFixture: runtime.environment.usesFixtures,
                        hidesDeveloperStatus: runtime.hidesDeveloperStatus
                    ))
            }
            #if DEBUG
            .sheet(isPresented: $showsGallery) {
                StateGalleryView()
                    .modifier(RuntimeContextMarker(
                        environment: runtime.activeInstance?.environment,
                        isFixture: runtime.environment.usesFixtures,
                        hidesDeveloperStatus: runtime.hidesDeveloperStatus
                    ))
            }
            .sheet(isPresented: $showsMarkdownShowcase) {
                StreamMarkdownShowcaseView()
            }
            .sheet(isPresented: $showsPickerShowcase) {
                PickerUIShowcaseView()
            }
            .confirmationDialog(Text(DeveloperText.resetFixtureConfirm), isPresented: $confirmsReset) {
                Button(DeveloperText.resetFixture, role: .destructive) {
                    let scenario = runtime.environment.scenario
                    Task { resetFailed = !(await runtime.apply(scenario)) }
                }
                .accessibilityIdentifier("developer.resetFixture.confirm")
                Button(L10n.commonCancel.key, role: .cancel) { }
            }
            .alert(Text(DeveloperText.fixtureError), isPresented: $resetFailed) {
                Button(L10n.commonDone.key, role: .cancel) { }
            }
            #endif
        }
    }
}

/// Build-variant metadata: channel, version, build number and git provenance.
struct DeveloperBuildSection: View {
    var staging = false
    private var info: BuildInfo { BuildInfo.current }

    var body: some View {
        Section {
            LabeledContent(DeveloperText.build, value: DeveloperText.buildLabel(staging: staging))
                .accessibilityIdentifier("developer.build.label")
            LabeledContent(DeveloperText.channel, value: info.displayLabel)
                .accessibilityIdentifier("developer.build.channel")
            LabeledContent(DeveloperText.version, value: info.version)
                .accessibilityIdentifier("developer.build.version")
            LabeledContent(DeveloperText.buildNumber, value: info.buildNumber)
                .accessibilityIdentifier("developer.build.buildNumber")
            LabeledContent(DeveloperText.commit) {
                Text(verbatim: info.gitCommit)
                    .font(.footnote.monospaced())
                    .textSelection(.enabled)
                    .accessibilityIdentifier("developer.build.commit")
            }
            LabeledContent(DeveloperText.branch) {
                Text(verbatim: info.gitBranch)
                    .font(.footnote.monospaced())
                    .textSelection(.enabled)
                    .accessibilityIdentifier("developer.build.branch")
            }
            LabeledContent(DeveloperText.buildTime) {
                Text(verbatim: info.buildTime)
                    .font(.footnote.monospaced())
                    .textSelection(.enabled)
                    .accessibilityIdentifier("developer.build.time")
            }
        }
    }
}

struct DeveloperEnvironmentSection: View {
    let runtime: AppRuntime
    let serviceSelection: ServiceSelectionContext
    var onExitFixture: ((Bool) async -> Void)? = nil
    var reopenAfterExit = true
    @State private var configurationRetryFailed = false

    var body: some View {
        Section(DeveloperText.environment) {
            #if DEBUG
            if runtime.environment.usesFixtures {
                Text(DeveloperText.fixture)
                Button(DeveloperText.exitFixture) {
                    Task {
                        if let onExitFixture {
                            await onExitFixture(false)
                        } else {
                            await runtime.exitFixture()
                        }
                    }
                }
                .accessibilityIdentifier("developer.tools.exitFixture")
                Button(DeveloperText.switchEnvironment) {
                    Task {
                        if let onExitFixture {
                            await onExitFixture(reopenAfterExit)
                        } else {
                            await runtime.exitFixture(openDeveloperTools: reopenAfterExit)
                        }
                    }
                }
                .accessibilityIdentifier("developer.tools.switchEnvironment")
            }
            #endif
            if !runtime.environment.usesFixtures {
                if serviceSelection.configuration != nil {
                    ServiceSelectionView(showsDeveloperOptions: true, context: serviceSelection)
                } else {
                    Text(DeveloperText.configurationUnavailable).foregroundStyle(.secondary)
                    Button(L10n.commonRetry.key) {
                        Task { configurationRetryFailed = !(await runtime.retryConfiguration()) }
                    }
                    if configurationRetryFailed {
                        Text(DeveloperText.configurationUnavailable).foregroundStyle(.red)
                    }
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
                Text(verbatim: runtime.settings.coreRevision)
                    .font(.footnote.monospaced())
                    .accessibilityIdentifier("settings.coreRevision")
            }
            LabeledContent(L10n.settingsStorage.key) {
                Text(verbatim: runtime.dataDirectory.path)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .accessibilityIdentifier("settings.dataPath")
            }
        }
    }
}
#endif
