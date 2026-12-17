// Debug-only, backend-free StreamMarkdown showcase (acceptance AC-5).
//
// It renders the complete synthetic sample from
// `StreamMarkdownShowcaseSample` plus a simulated streaming session that appends
// token-sized chunks with `isStreaming == true` and then commits the text. It
// needs no Core, no network and no scenario fixture; the scenario catalog cannot
// host it because every catalog id maps to a Rust `state::scenario_by_id`
// fixture, so reach it from Xcode previews or a Debug build.
//
// Strings are developer-facing English only: this file is Debug-only and the
// user-facing transcript copy still comes from the app's string catalog.

#if DEBUG
import SwiftUI

struct StreamMarkdownShowcaseView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var streamedText = ""
    @State private var isStreaming = false
    @State private var streamTask: Task<Void, Never>?

    /// Shared configuration so the SwiftMath layout cache survives the
    /// per-chunk body re-evaluation of the streaming section.
    static let configuration: StreamMarkdownConfiguration = {
        var configuration = StreamMarkdownConfiguration()
        configuration.mathRenderer = SwiftMathRenderer.shared
        configuration.customCodeBlockView = { language, content in
            guard language?.lowercased() == "mermaid" else { return nil }
            return AnyView(StreamMarkdownShowcaseCustomBlock(content: content))
        }
        return configuration
    }()

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 20) {
                    streamingHeader
                    StreamMarkdownView(
                        text: streamedText,
                        isStreaming: isStreaming,
                        configuration: Self.configuration
                    )
                    .accessibilityIdentifier("showcase.streaming")

                    Divider()

                    Text("Complete sample")
                        .font(.title2.weight(.semibold))
                        .accessibilityAddTraits(.isHeader)
                        .accessibilityIdentifier("showcase.fullHeader")
                    StreamMarkdownView(
                        text: StreamMarkdownShowcaseSample.full,
                        configuration: Self.configuration
                    )
                    .accessibilityIdentifier("showcase.full")
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding()
            }
            .navigationTitle("StreamMarkdown")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                        .accessibilityIdentifier("showcase.done")
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Replay") { startStreaming() }
                        .accessibilityIdentifier("showcase.replay")
                }
            }
            .onAppear {
                if streamedText.isEmpty { startStreaming() }
            }
            .onDisappear { streamTask?.cancel() }
        }
    }

    private var streamingHeader: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Text("Simulated streaming session")
                    .font(.headline)
                Text(isStreaming ? "streaming" : "committed")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(isStreaming ? Color.accentColor : Color.secondary)
                    .accessibilityIdentifier("showcase.streamingState")
            }
            Text("\(streamedText.utf8.count) of \(StreamMarkdownShowcaseSample.streamingSource.utf8.count) bytes")
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("showcase.streamingProgress")
        }
        .accessibilityElement(children: .combine)
    }

    private func startStreaming() {
        streamTask?.cancel()
        streamedText = ""
        isStreaming = true
        let chunks = StreamMarkdownShowcaseSample.streamingChunks
        streamTask = Task { @MainActor in
            for chunk in chunks {
                guard !Task.isCancelled else { return }
                streamedText += chunk
                // ~60 chunks per second models a model token stream; the
                // component coalesces its own redraws to roughly 30 Hz.
                try? await Task.sleep(nanoseconds: 16_000_000)
            }
            isStreaming = false
        }
    }
}

/// Placeholder for the `customCodeBlockView` slot: a real app would render a
/// Mermaid diagram here.
private struct StreamMarkdownShowcaseCustomBlock: View {
    let content: String

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "square.3.layers.3d")
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Custom code-block slot")
                    .font(.caption.weight(.semibold))
                Text(content)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .padding(10)
        .background(Color.secondary.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
        .accessibilityElement(children: .combine)
    }
}

#Preview("StreamMarkdown showcase") {
    StreamMarkdownShowcaseView()
}

#Preview("Full sample (static)") {
    NavigationStack {
        ScrollView {
            StreamMarkdownView(
                text: StreamMarkdownShowcaseSample.full,
                configuration: StreamMarkdownShowcaseView.configuration
            )
            .padding()
        }
        .navigationTitle("Complete sample")
        .navigationBarTitleDisplayMode(.inline)
    }
}

#Preview("Streaming mid-state") {
    NavigationStack {
        ScrollView {
            StreamMarkdownView(
                text: String(StreamMarkdownShowcaseSample.streamingSource.prefix(600)),
                isStreaming: true,
                configuration: StreamMarkdownShowcaseView.configuration
            )
            .padding()
        }
    }
}

#endif
