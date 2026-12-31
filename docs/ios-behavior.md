# iOS client behavior

Product behavior and contracts moved out of [ios.md](ios.md): launch and navigation, client configuration and Cloud sign-in, composer submissions, diagnostics visibility and session questions. Build, test and CI instructions stay in ios.md.

## Launch and navigation

A paired launch is conversation-first through launch restore: the shell dispatches
Core `Bootstrap`, which publishes the cached shell (Hosts, auth and the last or
default Host's cached sessions) before any network read and then refreshes the
authoritative shell, Cloud directory and Host sessions on background branches.
Launch restore routes from that projection: a Cloud auto-opened Host wins,
otherwise it selects the remembered last-session Host when it is still
authorized, otherwise the default Host, first online Host or first Host. It
shows that Host's sessions from the cached projection while the service refresh
runs. With no local projection (first launch or a signed-out Cloud install) the
root keeps the restoring state until the authoritative account read lands, then
loads the selected Host's first session page. For live profiles, cold start **Policy A** resumes the remembered
`lastSessionId` only when the remembered Host and session are still present and
the session is running or waiting for user confirmation; otherwise the Main
Workbench is shown instead of opening a session. Fixture scenarios open the
remembered session or the first session. A missing remembered session does not
fall back to the most recent session. Deep links and sessions opened while
bootstrap is in flight win over the default landing. The root shows an explicit
restoring, no-Host, no-session or error state instead of a Host list; no-session
and error states offer "Choose session" or retry.

## Foreground and background

Backgrounding flushes the app log inside a bounded background execution
assertion, pauses the open conversation (draft persistence and Core watch stop)
and stops the Host monitor. Foregrounding is a silent resume: the last
authorized frame stays on screen, no blocking overlay is shown, and the shell
dispatches Core `Resume` so Host monitoring restarts and the current Host's
sessions reload in the background; the open conversation's watch is reattached
by its own task. A revoked device short-circuits the resume. A network path
regain dispatches `NetworkRestored` once the scene is active and resumed, so a
reconnect sleeping on its backoff starts immediately.

Host and session switching is adaptive. Below 720 pt of available width the app
keeps the bottom-sheet switcher opened from the conversation toolbar
(`sessions.hostSwitcher`, medium/large presentation detents). At 720 pt and
wider it shows a persistent 300 pt left sidebar beside the conversation in an
`HStack`, separated by a `Divider`, and hides the toolbar button. The breakpoint helper lives in `AdaptiveLayout`; iPhone portrait widths
stay compact, iPhone landscape, iPad, and wide Mac Catalyst windows show the
sidebar, and narrower Catalyst windows fall back to the sheet.

The sheet and sidebar share `SessionSwitcherContent`, so both list authorized
Hosts and the selected Host's sessions with the same states, selection
checkmarks and actions. The switcher is sessions-first: the current Host is a
compact `Menu` picker row above the list; sessions are grouped by workspace
(`cwd` basename, skipped when a Host has only one workspace) with one-line rows
showing running state, title and relative/short last-active time. During the
current app run, the switcher retains the last Host list and each visited Host's
sessions, so reopening it or returning to a Host displays those lists
immediately. Pull to refresh requests current data; when refresh fails, the
previous list remains visible with an error and retry. Tapping a session
replaces the root conversation (and dismisses the sheet when open). The sheet
toolbar and sidebar header offer a new-session button when the selected Host
supports creation. Adding a Host remains available in Settings. The compact
switcher uses a plain list with a Close control; the wide sidebar uses a native
sidebar list over `.regularMaterial` without Close. Settings
(`sessions.settings`) is available from the toolbar, and diagnostics is
available in Settings.
Forget and revoke return to the invitation flow and clear the conversation and
identity-scoped switcher state: the selected Host, pending routes, remembered
create choice, cached attachment files and decoded images. Starred workspace
pins in the session-list workspace rail are a device-local UI preference
persisted by `@AppStorage("sessions.pinnedWorkspaces.v1")`; they are not
session or identity state and are intentionally not cleared on forget, revoke
or sign-out.

A confirmed create or fork result that arrives after its sheet was dismissed is
retained by Core and surfaced as a one-time "session created, open?" notice
instead of being reported as a failure; a normal in-sheet success still opens
the session directly.

The composer displays a pending queue above the input only while it has items.
Outgoing messages enter the transcript when submitted; sending, failed, and
unconfirmed states appear with their own message, while accepted messages have
no success label. A running session retains a Stop action near the composer.

Orientations: iPhone supports portrait, landscape left and landscape right
(upside-down remains disabled); iPad supports all four. The app keeps automatic
light/dark appearance. Mac Catalyst windows resize freely, including across the
720 pt breakpoint; no hard minimum window size is imposed.

## Client configuration

The app has one authoritative TOML at
`Application Support/WhaleRein/client/app.toml`. Its `[app]` section stores the
committed `active_instance` and `reasoning_visible`; each `[instances.<id>]`
table uses the typed Core `ClientConfig` fields with paths relative to the app
document. The binding creates a fresh document containing `cloud-production`
and `standalone` only when absent. Legacy root `preferences.json`/`core/` files
are never read, migrated or deleted.

Per-instance materialized Core configuration lives at
`client/instances/<id>/instance.toml`, Core state under
`client/instances/<id>/data`, and an imported Standalone private CA at
`client/instances/<id>/ca.pem`. All document writes are atomic; activation
writes and validates the materialized instance before committing
`app.active_instance`, so a failed write keeps the previous selection.
Cloud instances without an imported CA use the iOS platform verifier for both
HTTPS and WebSocket; an imported CA replaces that trust for the instance.

The Cloud welcome screen offers hosted sign-in and a self-hosted action that
switches to Standalone; Settings offers Cloud production and Standalone service
selection. Developer Tools (Debug and Preview) also offers Staging and Local.
Local requires no imported CA: it targets `*.local.whalerein.com` with the iOS
platform verifier, and importing a custom CA remains optional. Importing the
mkcert rootCA is only the fallback for a local stack that still signs
`local.whalerein.com` with mkcert. Switching requires explicit confirmation,
prepares the destination, rebuilds
the `AppStateBridge` and activation models for the new instance, and fences
callbacks and events from the previous activation with a generation counter. Each instance
has its own data directory, draft/cache state and Keychain service
`com.whalerein.ios.secrets.<instanceId>` (staging
`com.whalerein.ios.staging.secrets.<instanceId>`). A failed switch returns an
error and keeps the old runtime.

Debug scenarios construct `AppStateBridge` from Core's built-in Rust scenarios
(`MobileAppController.scenario(scenarioId:)`) with an in-memory app
configuration. A normal launch constructs a live `AppStateBridge` from the
active instance's materialized `config_path`. If Core cannot initialize, the
app shows the localized unavailable state instead of crashing.

A Cloud instance shows the official hosted sign-in as the primary welcome
action. Cloud mode never exposes Standalone invitation pairing as a route: the
host switcher, Settings, the no-Host empty state and the computer directory offer
no "Add Host" or self-hosted pairing entry. Instead the welcome page secondary
self-hosted action and the paired-state "add computer" entries open one
`StandalonePairingFlowView` container: camera-first QR scanning, a clipboard quick
action when the pasteboard holds a `whalerein://pair` link, a native manual-link
sheet over the live camera, and a self-signed-CA sheet in the top-right toolbar
menu. On Cloud the container materializes
`instances/standalone/instance.toml` through Core's `appConfigPrepareInstance` and
holds an in-memory Standalone bridge, but it never writes `app.active_instance`:
back, cancel, a process kill or a revocation destroys the temporary bridge and
leaves Cloud selected. Importing or removing a CA in the CA sheet rewrites only the
Standalone instance config and reloads only that temporary bridge; when the
active instance is already Standalone the same intent reloads the activation
instead, so Core re-reads the trust root. Only a completed Core pairing persists
`activate(id: "standalone")` and replaces the AppRuntime activation, transitioning
straight into the paired workspace without an intermediate confirmation screen; a failed
activation switch after the pairing leaves the document unchanged and surfaces
the single switch-failure alert. A `whalerein://pair` link opened from another app
enters the same container (queued on its pairing model when the container is
already open); a link delivered while an unpaired Standalone instance is active
still goes to the inline invitation entry. The clipboard quick action is shown
from `UIPasteboard.hasStrings` only, because reading the contents on appearance
raises the iOS paste prompt; the contents are read and validated on the explicit
tap before use. A `tls_untrusted` pairing failure opens
the CA sheet in place and retries automatically after import, and an insecure `http://` invitation shows a
text and icon warning on the fingerprint page before it can be confirmed. An
HTTPS invitation that carries the Hub fingerprint as an out-of-band `fp`
parameter needs no fingerprint page: Core verifies the Noise responder against
the scanned value and the flow shows a short connecting overlay and a paired
checkmark instead. The fingerprint page remains the fallback for plaintext HTTP
and for legacy links without `fp`, and is driven by Core's side-effect-free
`pairing_preflight` facts (canonical server origin, plaintext and local-network
flags, bound-server conflict) plus the confirmed Host fingerprint. A conflict
with a different bound self-hosted server is rejected before any pairing traffic starts. The active
instance's `isStandalone` flag is the only mode test; Cloud mode is never
inferred from a missing Cloud model. Cloud Settings hides the device-management
forget/revoke page, and a device reset can never route a Cloud instance into
invitation pairing.

Camera and local-network access are declared in both Info.plist channels
(`NSCameraUsageDescription`, `NSLocalNetworkUsageDescription`) and localized
through `Resources/InfoPlist.xcstrings`. A denied or unavailable camera drops
directly into the inline pairing-link entry form (with an inline Paste action and
an "Open Settings" link when permission is denied), so the flow never dead-ends. ATS is unchanged on purpose: Core performs HTTP/WebSocket
I/O with its own rustls client instead of URLSession, so App Transport Security
does not gate a self-hosted `http://` server, and the app still refuses silent
`https -> http` downgrades in Core's `StandaloneFlexible` policy. Settings lists
the paired self-hosted computers from Core's `HostRow` projection with each
Host's fingerprint and Access origin; "remove this computer only" dispatches
Core's `RemoveStandaloneHost`, which keeps the instance paired and promotes or
clears the remaining Host selection, while the page also manages the self-signed
CA and states that self-hosted mode has no official push channel.
Swift opens the URL returned by Core in
`ASWebAuthenticationSession` with callback
scheme `whalerein`; it never renders credential fields, and Passkey/email are
handled by the hosted page. Core owns the attempt ID, PKCE S256 verifier,
Cloud-issued state, local credential/revocation material and exchange, all
outside the Swift boundary. Cancellation, expiry, replay, a mismatched state,
a wrong account/workspace scope and a callback for a replaced activation or
instance never establish a session. Before cancelling the live system sheet or
forwarding an app-level callback, the app ignores any callback whose
form-decoded OAuth state differs from the live attempt's authorization state; a
missing expected state falls back to Core's exchange-time state validation.
Matching callbacks complete as before. An exchange whose response is lost after
Cloud may have committed the App Session (timeout, unavailable or offline) is
not reported as a definitive failure: the app asks Core to recover the pending
attempt with its stored credential (`CloudAuthRecover`) before a retry starts a
new attempt; a definitive rejection or expiry still never establishes a
session. Cancel is offered only while the attempt is starting or waiting for
the hosted callback; launch restore and the in-flight callback exchange have no
Cancel action. After sign-in the app shows the account
computer directory with empty, authorized-online, authorized-offline, eligible
connect and unavailable states; a session opens only after Core confirms the
computer grant. The account is restored on launch, Settings shows local
sign-out plus a pending remote sign-out, and `-ui-cloud-signed-in`,
`-ui-cloud-empty` and `-ui-cloud-unavailable` drive the deterministic Cloud
fixtures. Live Staging, Passkey, email and signed-iPhone behavior is not
verified in this environment.

`AppStateBridge` projects the shared Rust conversation store: committed
messages, streaming deltas, history pages, queue, approvals and questions all
come from one controller snapshot. Swift deduplicates committed message ids
against live updates, maps Source `deliveryModes`
(`start_if_idle`/`steer`/`enqueue_after_run`) and `interrupt` without inventing
support, and treats the conversation store's ready state as the online signal.

## Notifications and Live Activity

The in-app notification settings page selects which events alert the user; the
system permission prompt is shown only from an explicit user action, never on
cold launch. At standard text sizes the prompt is a medium sheet; at
accessibility Dynamic Type sizes it becomes a large, scrollable sheet so its
title, body and "Enable notifications" action remain readable instead of being
compressed. The page re-reads OS authorization and the Live Activities
capability on appear/foreground, so "not asked yet", "denied" and "unsupported
on this device" are distinct states.

Cloud remote alerts arrive through the Notification Service Extension. The
extension enriches a locally known alert with the session title stored in the
App Group index unless "Hide session title on lock screen" is on, in which case
the lock screen and VoiceOver use the localized phase label; it sets
`threadIdentifier` to the opaque `routeKey` so notifications from the same
session group together in Notification Center, and attaches routing ids only
when local metadata exists, so a tap deep-links to the session and a
privacy-hidden card can still be tapped. Payloads carry only the phase enum and
the opaque route key; titles, prompts and tokens never leave the device. A
malformed or foreign payload is shown untouched. The content handler is called
exactly once, and the time-expiry callback delivers the best attempt so the
system never drops the notification. The app keeps the App Group index warm
from the session list, not only from alerts and open Live Activities, and
prunes entries for Hosts that are no longer in the shell. Local attention
notifications keep the app badge aligned with the count of distinct unviewed
attention sessions, without overwriting an APNs-managed badge while remote
delivery is active.

Tapping a local or enriched remote alert opens its session. The same route is
used by `whalerein://session?host=<id>&session=<id>[&focus=approval|question]`
links and by a Live Activity tap: while a card is awaiting approval or a
question answer its `widgetURL` carries `focus=approval` or `focus=question`.
When the alert or link names a pending phase (the local notification's `phase`
key or the remote payload's phase), the shell queues a one-shot focus for the
opened conversation; once the pending slot renders, it selects the first
matching actionable approval or answerable question batch, presents that sheet
automatically and clears the focus. If the conversation settles without a
matching item, the focus is dropped. A valid alert that reaches the device
without local metadata carries only a route key: it can still show a banner,
but a tap closes any open conversation to show the session list (a cold-start
tap then continues with the normal landing) and never opens a foreign session.
A route whose Host is outside the current instance behaves the same way.

The Live Activity lock-screen, expanded-island, compact and minimal views draw
the resolved phase, host, pending count, optional stale hint and privacy flag.
When title privacy is on, the visible title becomes the phase label and the
assembled VoiceOver label announces the phase once, never leaking the hidden
title; the spoken label is owned by `SessionActivityDisplayModel` and shared by
the widget and snapshot fixtures. The compact island labels only its trailing
status (the leading brand mark is decorative), the widget's expanded bottom
content owns the expanded-island label and clamp, and tappable surfaces carry
the button trait. All text-bearing form factors clamp Dynamic Type at
`.accessibility1`; that is an intentional limit to fit the system geometry. A
terminal phase ends the card after the system dismissal window, and the card
shows a refresh hint once ActivityKit marks it stale. A session opened with an
already-terminal projection does not start a card; a card that is on screen
ends after the dismissal window when its turn completes. A card the user swipes
away stays dismissed for that turn even after another session is focused.
Enabling hidden titles ends the old-attributes card immediately; if the turn
completed or the conversation closed in the same update, the card is removed
instead of being kept for the dismissal window.
The coordinator serializes its mutating entry points (apply, scene activation,
system-dismissal reconciliation, disable and identity reset) with a FIFO
MainActor gate across provider awaits, so a foreground replay, disable, identity
reset or stale dismissal check cannot race an in-flight start or clear a newer
focus.

The routing/content decisions, shared routing keys and exactly-once gate are
covered by `NotificationPushPlanTests` (13 tests); tap routing and the metadata
index by `NotificationRuntimeWiringTests`, the Live Activity lifecycle by
`SessionLiveActivityCoordinatorTests`, and the sign-in attempt fence by
`CloudSignInRecoveryTests`. The Live Activity VoiceOver
label, source-level accessibility wiring and prompt sheet policy are covered by
`SessionActivityDisplayModelTests`, `LiveActivityAccessibilityWiringTests` and
`NotificationPermissionPromptTests`. The extension's own sources are not
compiled into a test target, so its remaining OS glue, APNs delivery and
ActivityKit rendering still need a signed device. Snapshot coverage and the
current known baseline failures are recorded in
[docs/ios.md](ios.md#golden-snapshot-tests).

## Composer submissions

Send and Stop each represent one user intent per submission. While a Send or
Stop submission is pending, that pending state is set synchronously before the
service call, the affordance (`canSend`/`canStop`) is disabled, and repeated
taps are coalesced so they never issue a second command. A definite failure
clears the pending state and permits retry; an accepted or uncertain receipt
stays recoverable through the existing command reconciliation, and a late
settlement of a failed submission never re-arms or acts on a newer intent.

## Diagnostics visibility

Core produces one immutable, redacted capture per explicit request. The iOS
screen (`DiagnosticsModel`) renders three views of those exact bytes: a grouped
summary, an always-available expandable full report, and the file offered to the
system share sheet. Swift does not filter, re-serialize or re-redact the
document, and no path uploads it. "New capture" is the only way to replace the
inspected snapshot; loading or previewing writes no file. A capture failure
clears the snapshot and offers no share action.

Tapping Share once stages a unique app-private temporary copy with file
protection, opens the system destination picker once (no intervening in-app
confirmation) and deletes the copy after completion or dismissal. A staging
failure opens no picker. Cancelling the system sheet sends nothing from the app.

Authorized local rows may show the selected profile's confirmed directory name
and OS family as decoration resolved from the verified Host binding. This
decoration lives only in the view model: the anonymous Host labels, the full
report, the shared file, logs and metrics never contain directory names, OS
families or the join key. A missing, ambiguous, switched-profile or
unauthorized binding falls back to the anonymous label.

The diagnostics entry point in the conversation toolbar is compiled only in
`DEBUG` builds. Release builds reach the same screen through the explicit
Settings support entry (`Settings > Diagnostics`), so support tooling does not
depend on a debug-only shortcut.

## Session questions

`AppController.OpenConversation` opens one Core observation selecting
Conversation and Questions on the same device transport. The controller owns
replacement and teardown, and app-level pairing and Host connection state stay
in the shell snapshot. Questions are `loading`, `current`, `stale`,
`unavailable` or
`unsupported`, and only a complete current collection can mean that no pending
questions exist. A batch carries its session, source epoch, version, digest,
phase and answerable/content-unavailable flags; edits survive an unchanged guard
and are discarded when the guard changes. Its projection includes an opaque
`guard_token` derived from those guard fields; the UI keys the editable draft
and row identity on that token so a replacement batch with a new guard starts
empty. The UI requires an explicit review
before submitting and Core revalidates the guard at invocation. The answer task
is independent of the visible observation, so closing or replacing a view does
not cancel it, and there is no discovery polling loop.

One-shot `listQuestions`/`getQuestion` and guarded `answerQuestion`/
`cancelQuestionAnswer` are flat binding APIs; no wire or native DTO crosses into
Swift. The question fixture appears only when the app is launched with
`-ui-questions`.
