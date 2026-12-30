// Frameless status overlays for the scan-first standalone pairing flow.
//
// Between a QR read and Core's terminal pairing result a soft full-screen dim
// quiets the viewfinder behind a bare ProgressView + label, then swaps cleanly
// to a green checkmark + "Paired" once Core confirms the Host. Avoiding a
// boxed HUD matches modern Apple HIG and prevents high-contrast QR modules
// from bleeding through a small translucent card.

import SwiftUI

/// Frameless "Connecting…" indicator shown while Core completes the pairing.
struct StandalonePairingConnectingOverlay: View {
    var body: some View {
        VStack(spacing: 14) {
            ProgressView()
                .controlSize(.large)
                .tint(.white)
                .accessibilityHidden(true)
            Text(L10n.standalonePairingConnecting.key)
                .font(.headline)
                .foregroundStyle(.white)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("standalone.connecting")
    }
}

/// Frameless "Paired" confirmation shown once Core reports the completed pairing.
struct StandalonePairingPairedOverlay: View {
    var body: some View {
        VStack(spacing: 14) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 48, weight: .semibold))
                .foregroundStyle(.green)
                .accessibilityHidden(true)
            Text(L10n.standalonePairingPaired.key)
                .font(.headline)
                .foregroundStyle(.white)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("standalone.completed")
    }
}
