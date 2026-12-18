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
                    .padding(.top, 6)
                    .padding(.trailing, 10)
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
        Text(verbatim: text)
            .font(.caption2.weight(.bold))
            .kerning(0.5)
            .foregroundStyle(.orange)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(.thinMaterial, in: Capsule())
            .overlay(
                Capsule().strokeBorder(Color.orange.opacity(0.6), lineWidth: 0.5)
            )
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(Text(verbatim: text))
    }
}
#endif
