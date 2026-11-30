// Debug-only gallery. All entries come from ScenarioCatalog.
#if DEBUG
import SwiftUI

struct StateGalleryView: View {
    @Environment(AppRuntime.self) private var runtime
    @Environment(\.dismiss) private var dismiss
    @State private var showsFailure = false

    var body: some View {
        let owner = runtime.legacy
        let generation = owner.activationGeneration
        return NavigationStack {
            StateGalleryContent(
                currentScenario: runtime.environment.scenario.id,
                isApplying: runtime.isTransitioning
            ) { scenario in
                Task {
                    if await runtime.apply(scenario, for: owner, generation: generation) {
                        dismiss()
                    } else {
                        showsFailure = true
                    }
                }
            }
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(L10n.commonDone.key) { dismiss() }
                        .accessibilityIdentifier("gallery.done")
                }
            }
            .alert(Text(DeveloperText.fixtureError), isPresented: $showsFailure) {
                Button(L10n.commonDone.key, role: .cancel) { }
            }
        }
    }
}

struct StateGalleryContent: View {
    let currentScenario: String?
    var isApplying = false
    let select: (Scenario) -> Void
    @State private var query = ""

    private var groups: [(category: Scenario.Category, scenarios: [Scenario])] {
        let filtered = query.isEmpty ? ScenarioCatalog.all : ScenarioCatalog.all.filter {
            $0.id.localizedCaseInsensitiveContains(query)
                || DeveloperText.scenarioTitle($0).localizedCaseInsensitiveContains(query)
                || DeveloperText.scenarioNotes($0).localizedCaseInsensitiveContains(query)
                || $0.title.localizedCaseInsensitiveContains(query)
                || $0.notes.localizedCaseInsensitiveContains(query)
        }
        return Scenario.Category.allCases.compactMap { category in
            let scenarios = filtered.filter { $0.category == category }
            return scenarios.isEmpty ? nil : (category, scenarios)
        }
    }

    var body: some View {
        List {
            if let currentScenario {
                Section {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(DeveloperText.currentScenario)
                        Text(currentScenario)
                            .font(.footnote.monospaced())
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(Text(DeveloperText.currentScenario))
                    .accessibilityValue(Text(
                        ScenarioCatalog.scenario(id: currentScenario).map(DeveloperText.scenarioTitle)
                            ?? DeveloperText.liveScenario
                    ))
                    .accessibilityIdentifier("gallery.current")
                }
            }
            ForEach(groups, id: \.category) { group in
                Section(DeveloperText.category(group.category)) {
                    ForEach(group.scenarios) { scenario in
                        Button { select(scenario) } label: {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(DeveloperText.scenarioTitle(scenario))
                                    .font(.body.weight(.medium))
                                Text(scenario.id)
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .accessibilityHidden(true)
                                Text(DeveloperText.scenarioNotes(scenario)).font(.caption).foregroundStyle(.secondary)
                                Text(String(format: DeveloperText.opensScenario, DeveloperText.entry(scenario.entry)))
                                    .font(.caption2).foregroundStyle(.tertiary)
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .disabled(isApplying)
                        .accessibilityIdentifier("gallery.scenario.\(scenario.id)")
                    }
                }
            }
        }
        .overlay {
            if isApplying { ProgressView() }
        }
        .searchable(text: $query, prompt: Text(DeveloperText.searchScenarios))
        .navigationTitle(DeveloperText.galleryTitle)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Text("DEBUG").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            }
        }
    }
}
#endif
