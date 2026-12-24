// Persistent developer environment watermark.
//
// The badge names the active backend so a build pointed at Staging or Local is
// never mistaken for production. It is compiled into the view tree only when
// `ENABLE_DEV_TOOLS` is defined, and is additionally suppressed by the
// developer-tools "hide developer status" toggle. Product builds render
// nothing: the modifier body is empty outside developer builds.

import SwiftUI

enum EnvironmentWatermark {
    /// Backend label for the watermark. `nil` means "do not render": a
    /// production Cloud instance and a missing environment (treated as
    /// production) stay unbadged.
    static func label(for environment: AppCloudEnvironment?) -> String? {
        guard let environment else { return nil }
        switch environment {
        case .staging:
            return "STAGING"
        case .local:
            return "LOCAL"
        case .production:
            return nil
        }
    }

    /// Root watermark label: unbadged in product builds and whenever the
    /// developer-tools toggle hides developer status.
    @MainActor
    static func text(for runtime: AppRuntime) -> String? {
        #if ENABLE_DEV_TOOLS
        guard !runtime.hidesDeveloperStatus else { return nil }
        return label(for: runtime.activeInstance?.environment)
        #else
        return nil
        #endif
    }
}

extension View {
    /// Adds the developer environment watermark when `label` is non-nil and
    /// developer tools are compiled in. Never renders in product builds.
    @ViewBuilder
    func developerEnvironmentWatermark(_ label: String?) -> some View {
        #if ENABLE_DEV_TOOLS
        if let label {
            overlay(alignment: .topTrailing) {
                EnvironmentWatermarkBadge(text: label)
                    .ignoresSafeArea(edges: .top)
                    .allowsHitTesting(false)
                    .accessibilityIdentifier("developer.environmentWatermark")
            }
        } else {
            self
        }
        #else
        self
        #endif
    }
}

#if ENABLE_DEV_TOOLS
private struct EnvironmentWatermarkBadge: View {
    let text: String

    var body: some View {
        ZStack {
            Text(verbatim: text)
                .font(.system(size: 8.5, weight: .bold))
                .kerning(0.5)
                .foregroundStyle(.white)
                .frame(width: 112, height: 15)
                .background(Color.orange.opacity(0.88))
                .rotationEffect(.degrees(45))
                .position(x: 46, y: 30)
        }
        .frame(width: 82, height: 82)
        .clipped()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(verbatim: text))
    }
}
#endif
