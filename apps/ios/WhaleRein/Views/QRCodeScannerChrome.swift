// Viewfinder chrome and the UIKit preview host for the pairing camera.
//
// Split out of `QRCodeScannerView` so the scanner view stays inside the view
// line budget. These types only draw the scrim, reticle and corner brackets and
// hand the capture layer to a UIKit host; recognition, pause and authorization
// stay with the scanner view.

import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

/// Dark scrim with a centered rounded cutout that frames the viewfinder.
struct ScannerScrimOverlay: View {
    let cutoutSize: CGFloat
    let cornerRadius: CGFloat
    let verticalOffset: CGFloat

    var body: some View {
        ZStack {
            Color.black.opacity(0.48)
            RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                .frame(width: cutoutSize, height: cutoutSize)
                .offset(y: verticalOffset)
                .blendMode(.destinationOut)
        }
        .compositingGroup()
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Four corner brackets that trace the scan cutout without closing it.
struct ScannerReticle: View {
    var body: some View {
        ScannerCornerBrackets(length: 28, cornerRadius: 20)
            .stroke(.white, style: StrokeStyle(lineWidth: 4, lineCap: .round, lineJoin: .round))
            .shadow(color: .black.opacity(0.35), radius: 4, y: 1)
            .accessibilityHidden(true)
    }
}

struct ScannerCornerBrackets: Shape {
    let length: CGFloat
    let cornerRadius: CGFloat

    func path(in rect: CGRect) -> Path {
        var path = Path()
        let r = min(cornerRadius, length)
        let l = length

        // Top-left
        path.move(to: CGPoint(x: rect.minX, y: rect.minY + l))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.minY + r))
        path.addQuadCurve(to: CGPoint(x: rect.minX + r, y: rect.minY), control: CGPoint(x: rect.minX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.minX + l, y: rect.minY))
        // Top-right
        path.move(to: CGPoint(x: rect.maxX - l, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX - r, y: rect.minY))
        path.addQuadCurve(to: CGPoint(x: rect.maxX, y: rect.minY + r), control: CGPoint(x: rect.maxX, y: rect.minY))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.minY + l))
        // Bottom-right
        path.move(to: CGPoint(x: rect.maxX, y: rect.maxY - l))
        path.addLine(to: CGPoint(x: rect.maxX, y: rect.maxY - r))
        path.addQuadCurve(to: CGPoint(x: rect.maxX - r, y: rect.maxY), control: CGPoint(x: rect.maxX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.maxX - l, y: rect.maxY))
        // Bottom-left
        path.move(to: CGPoint(x: rect.minX + l, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX + r, y: rect.maxY))
        path.addQuadCurve(to: CGPoint(x: rect.minX, y: rect.maxY - r), control: CGPoint(x: rect.minX, y: rect.maxY))
        path.addLine(to: CGPoint(x: rect.minX, y: rect.maxY - l))

        return path
    }
}

/// Hosts the capture session's preview layer inside the SwiftUI hierarchy.
struct CameraPreviewLayerView: UIViewRepresentable {
    let layer: CALayer?

    func makeUIView(context: Context) -> PreviewContainerView {
        let view = PreviewContainerView()
        view.backgroundColor = .black
        view.attach(layer)
        return view
    }

    func updateUIView(_ uiView: PreviewContainerView, context: Context) {
        uiView.attach(layer)
    }
}

final class PreviewContainerView: UIView {
    private weak var preview: CALayer?

    func attach(_ layer: CALayer?) {
        guard preview !== layer else {
            preview?.frame = bounds
            return
        }
        preview?.removeFromSuperlayer()
        preview = layer
        guard let layer else { return }
        layer.frame = bounds
        self.layer.addSublayer(layer)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        preview?.frame = bounds
    }
}
