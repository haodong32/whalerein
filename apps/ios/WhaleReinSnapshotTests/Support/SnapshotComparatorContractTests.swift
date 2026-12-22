// Contract tests for the snapshot comparator's byte budget.
//
// With `perceptualPrecision: 1.0`, swift-snapshot-testing compares sRGB 8-bit
// premultiplied RGBA bytes. On a 786×1704 screenshot `precision: 0.999` allows
// 5,357 differing bytes (0.1% of 5,357,376 bytes), not 0.1% of pixels. These
// tests pin the boundary and prove a realistic 1pt text shift still fails; they
// never touch committed baselines.

import SnapshotTesting
import UIKit
import XCTest

final class SnapshotComparatorContractTests: XCTestCase {
    private let tolerance = Snapshotting<UIImage, UIImage>.image(
        precision: SnapshotHarness.precision,
        perceptualPrecision: SnapshotHarness.perceptualPrecision,
        scale: SnapshotHarness.displayScale
    )

    func testToleranceIsByteBudgetAndCatchesTextShift() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("WhaleReinSnapshotContract-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }

        // 786×1704 scale-1 canvas: two black rows differ in 4,716 bytes
        // (786 × 2 × 3 RGB bytes), three rows in 7,074 bytes. The 0.999 budget
        // for 786×1704 is 5,357 bytes, so the first passes and the second fails.
        let baseline = image(width: 786, height: 1704, scale: 1) { _, _ in }
        let underBudget = image(width: 786, height: 1704, scale: 1) { context, _ in
            context.setFillColor(UIColor.black.cgColor)
            context.fill(CGRect(x: 0, y: 500, width: 786, height: 2))
        }
        let overBudget = image(width: 786, height: 1704, scale: 1) { context, _ in
            context.setFillColor(UIColor.black.cgColor)
            context.fill(CGRect(x: 0, y: 500, width: 786, height: 3))
        }
        XCTAssertNil(
            compare(reference: baseline, candidate: underBudget, name: "budget-under", directory: directory),
            "4,716 differing bytes must fit the 5,357-byte budget"
        )
        XCTAssertNotNil(
            compare(reference: baseline, candidate: overBudget, name: "budget-over", directory: directory),
            "7,074 differing bytes must exceed the 5,357-byte budget"
        )

        // One changed pixel is a few bytes and must still pass.
        let dither = image(width: 786, height: 1704, scale: 1) { context, _ in
            context.setFillColor(UIColor.black.cgColor)
            context.fill(CGRect(x: 10, y: 10, width: 1, height: 1))
        }
        XCTAssertNil(
            compare(reference: baseline, candidate: dither, name: "dither", directory: directory),
            "a one-pixel glass dither is far inside the byte budget"
        )

        // A 1pt vertical text shift at display scale 2 (2px) is a real visual
        // regression and must exceed the budget.
        let textBaseline = textImage(y: 100)
        let textShifted = textImage(y: 101)
        XCTAssertNotNil(
            compare(
                reference: textBaseline,
                candidate: textShifted,
                name: "text-shift-1pt",
                directory: directory
            ),
            "a 1pt text shift must still fail the pixel/byte gate"
        )
    }

    private func image(
        width: Int,
        height: Int,
        scale: CGFloat,
        draw: (CGContext, CGSize) -> Void
    ) -> UIImage {
        let format = UIGraphicsImageRendererFormat()
        format.scale = scale
        format.opaque = true
        let pointSize = CGSize(width: CGFloat(width) / scale, height: CGFloat(height) / scale)
        let renderer = UIGraphicsImageRenderer(size: pointSize, format: format)
        return renderer.image { context in
            UIColor.white.setFill()
            context.fill(CGRect(origin: .zero, size: pointSize))
            draw(context.cgContext, pointSize)
        }
    }

    private func textImage(y: CGFloat) -> UIImage {
        image(width: 786, height: 1704, scale: 2) { _, size in
            let paragraph = NSMutableParagraphStyle()
            paragraph.lineSpacing = 4
            let attributes: [NSAttributedString.Key: Any] = [
                .font: UIFont.systemFont(ofSize: 20, weight: .semibold),
                .foregroundColor: UIColor.black,
                .paragraphStyle: paragraph,
            ]
            let text = """
                The quick brown fox jumps over the lazy dog.
                Pack my box with five dozen liquor jugs.
                How vexingly quick daft zebras jump.
                Sphinx of black quartz, judge my vow.
                """
            (text as NSString).draw(
                with: CGRect(x: 24, y: y, width: size.width - 48, height: 320),
                options: [.usesLineFragmentOrigin, .usesFontLeading],
                attributes: attributes,
                context: nil
            )
        }
    }

    private func compare(
        reference: UIImage,
        candidate: UIImage,
        name: String,
        directory: URL
    ) -> String? {
        _ = verifySnapshot(
            of: reference,
            as: tolerance,
            named: name,
            record: .all,
            snapshotDirectory: directory.path,
            file: #filePath,
            testName: "SnapshotComparatorContractTests/\(name)",
            line: #line
        )
        return verifySnapshot(
            of: candidate,
            as: tolerance,
            named: name,
            record: .never,
            snapshotDirectory: directory.path,
            file: #filePath,
            testName: "SnapshotComparatorContractTests/\(name)",
            line: #line
        )
    }
}
