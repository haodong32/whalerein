// The widget extension entry point. Phase 1 ships the live-activity widget only;
// a home-screen widget can join the same bundle later without a project change.

import SwiftUI
import WidgetKit

@main
struct WhaleReinWidgetsBundle: WidgetBundle {
    var body: some Widget {
        SessionLiveActivityWidget()
    }
}
