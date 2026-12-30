// QuickLook host for the composer's pre-send file preview.
//
// QuickLook is the native viewer for a staged local file (PDF, logs, images,
// archives). It reads the file itself, so this adapter performs no image
// decoding of its own and the image-IO boundary stays in `Platform/Imaging/`.

#if canImport(QuickLook)
import QuickLook
import SwiftUI

struct QuickLookPreview: UIViewControllerRepresentable {
    let urls: [URL]

    func makeCoordinator() -> Coordinator {
        Coordinator(urls: urls)
    }

    func makeUIViewController(context: Context) -> QLPreviewController {
        let controller = QLPreviewController()
        controller.dataSource = context.coordinator
        return controller
    }

    func updateUIViewController(_ uiViewController: QLPreviewController, context: Context) {}

    final class Coordinator: NSObject, QLPreviewControllerDataSource {
        private let urls: [URL]

        init(urls: [URL]) {
            self.urls = urls
        }

        func numberOfPreviewItems(in controller: QLPreviewController) -> Int {
            urls.count
        }

        func previewController(
            _ controller: QLPreviewController,
            previewItemAt index: Int
        ) -> any QLPreviewItem {
            urls[index] as NSURL
        }
    }
}
#endif
