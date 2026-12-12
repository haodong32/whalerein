// Cloud welcome and computer directory.
//
// The primary action opens the official hosted sign-in page in the system
// sheet. Self-hosted invitation pairing stays available as the secondary path,
// and the directory distinguishes empty, authorized, eligible, offline and
// unavailable computers. Sessions only open after Core confirms the grant.

import SwiftUI

struct CloudSignInRootView: View {
    let cloud: CloudSignInModel
    let serviceSelection: ServiceSelectionContext
    /// Authoritative Host status. Before the first snapshot exists the Cloud
    /// directory's own presence hint is the only available signal.
    let appState: AppStateBridge?
    /// Injected by the shell so this screen never reads the app environment.
    var onPairSelfHosted: () -> Void = {}
    var onOpenDeveloperTools: () -> Void = {}

    @State private var showsWelcomeSheet = true

    var body: some View {
        NavigationStack {
            if let account = cloud.account {
                CloudDirectoryView(cloud: cloud, account: account, appState: appState)
                    .navigationTitle(L10n.appName.key)
                    .largeNavigationTitle()
            } else {
                signedOutShell
            }
        }
        .sheet(isPresented: welcomeSheetBinding) {
            NavigationStack {
                CloudWelcomeView(
                    cloud: cloud,
                    serviceSelection: serviceSelection,
                    onPairSelfHosted: {
                        showsWelcomeSheet = false
                        Task { @MainActor in
                            onPairSelfHosted()
                        }
                    },
                    onDismiss: { showsWelcomeSheet = false }
                )
            }
            .presentationDetents([.large])
            .presentationDragIndicator(.visible)
        }
    }

    private var welcomeSheetBinding: Binding<Bool> {
        Binding(
            get: { cloud.account == nil && showsWelcomeSheet },
            set: { showsWelcomeSheet = $0 }
        )
    }

    private var signedOutShell: some View {
        ContentUnavailableView {
            Label(L10n.appName.key, systemImage: "bubble.left.and.bubble.right")
        } description: {
            Text(L10n.cloudWelcomeSubtitle.key)
        } actions: {
            reopenWelcomeButton
        }
        .navigationTitle(L10n.switcherTitle.key)
        .largeNavigationTitle()
        .toolbar {
            #if DEBUG
            ToolbarItem(placement: .topBarTrailing) {
                Button(action: onOpenDeveloperTools) {
                    Image(systemName: "wrench.and.screwdriver")
                }
                .accessibilityLabel(Text(DeveloperText.title))
                .accessibilityIdentifier("cloud.developerTools")
            }
            #endif
        }
    }

    @ViewBuilder
    private var reopenWelcomeButton: some View {
        let button = Button(L10n.cloudSignIn.key) {
            showsWelcomeSheet = true
        }
        .controlSize(.large)
        .accessibilityIdentifier("cloud.reopenWelcome")

        if #available(iOS 26.0, *) {
            button.buttonStyle(.glassProminent)
        } else {
            button.buttonStyle(.borderedProminent)
        }
    }
}

struct CloudWelcomeView: View {
    let cloud: CloudSignInModel
    let serviceSelection: ServiceSelectionContext
    var onPairSelfHosted: () -> Void = {}
    var onDismiss: (() -> Void)? = nil

    var body: some View {
        if cloud.isBusy {
            CloudSignInProgressView(phase: cloud.phase)
        } else {
            welcome
        }
    }

    private var welcome: some View {
        VStack(spacing: 0) {
            Spacer()

            VStack(spacing: 16) {
                Image("WhaleReinMark")
                    .renderingMode(.template)
                    .resizable()
                    .scaledToFit()
                    .frame(width: 64, height: 64)
                    .foregroundStyle(.primary)
                    .accessibilityHidden(true)

                Text(L10n.appName.key)
                    .font(.largeTitle.bold())
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("cloud.welcome.title")

                Text(L10n.cloudWelcomeSubtitle.key)
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 300)
            }
            .padding(.horizontal, 28)

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                Label {
                    Text(errorKey.key)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .font(.footnote)
                .foregroundStyle(.red)
                .multilineTextAlignment(.center)
                .padding(.top, 20)
                .padding(.horizontal, 28)
                .accessibilityIdentifier("cloud.error")
            }

            Spacer()
        }
        .frame(maxWidth: 440)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            CloudWelcomeActions(
                cloud: cloud,
                onPairSelfHosted: onPairSelfHosted
            )
            .padding(.horizontal, 24)
            .padding(.bottom, 16)
            .frame(maxWidth: 440)
            .frame(maxWidth: .infinity)
        }
        .background(Color(.systemBackground).ignoresSafeArea())
        .navigationTitle("")
        .inlineNavigationTitle()
        .toolbar {
            if let onDismiss {
                ToolbarItem(placement: .topBarTrailing) {
                    Button(role: .cancel, action: onDismiss) {
                        Image(systemName: "xmark")
                    }
                    .accessibilityLabel(L10n.commonCancel.key)
                    .accessibilityIdentifier("cloud.welcome.dismiss")
                }
            }
        }
    }
}

struct CloudDirectoryView: View {
    let cloud: CloudSignInModel
    let account: CloudAccount
    let appState: AppStateBridge?

    var body: some View {
        List {
            Section {
                VStack(alignment: .leading, spacing: 4) {
                    Text(String(format: L10n.cloudSignedInAs.string, account.email))
                        .font(.callout)
                        .accessibilityIdentifier("cloud.account")
                    Text(account.workspaceId)
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                }
                if cloud.logoutPending {
                    Text(L10n.cloudSignOutPending.key)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("cloud.logoutPending")
                }
            }

            Section(L10n.cloudDirectoryTitle.key) {
                directoryContent
            }

            if let errorKey = cloud.errorCode.map({ L10nKey.errorKey(for: $0) }) {
                Section {
                    Text(errorKey.key)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("cloud.error")
                }
            }

            Section {
                Button(role: .destructive) {
                    Task { await cloud.signOut() }
                } label: {
                    Text(L10n.cloudSignOut.key)
                }
                .accessibilityIdentifier("cloud.signOut")
            }
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await cloud.refreshDirectory()
        }
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    Task { await cloud.refreshDirectory() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .accessibilityLabel(L10n.cloudRefresh.key)
                .accessibilityIdentifier("cloud.refresh")
            }
        }
    }

    @ViewBuilder
    private var directoryContent: some View {
        switch cloud.directory {
        case .idle, .loading:
            HStack(spacing: 8) {
                ProgressView()
                Text(L10n.commonLoading.key)
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("cloud.directory.loading")
        case .empty:
            VStack(alignment: .leading, spacing: 6) {
                Text(L10n.cloudDirectoryEmptyTitle.key)
                    .font(.headline)
                Text(L10n.cloudDirectoryEmptyBody.key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .accessibilityIdentifier("cloud.directory.empty")
        case .unavailable(let code):
            VStack(alignment: .leading, spacing: 6) {
                Text(L10n.cloudDirectoryUnavailableTitle.key)
                    .font(.headline)
                    .accessibilityIdentifier("cloud.directory.unavailable")
                Text(L10nKey.errorKey(for: code).key)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Button(L10n.cloudRefresh.key) {
                    Task { await cloud.refreshDirectory() }
                }
                .accessibilityIdentifier("cloud.directory.retry")
            }
        case .loaded(let hosts):
            let shortIdCounts = hosts.reduce(into: [String: Int]()) { counts, host in
                counts[host.shortHostId, default: 0] += 1
            }
            ForEach(hosts) { host in
                let shortId = host.shortHostId
                CloudDirectoryHostRow(
                    cloud: cloud,
                    host: host,
                    hostIdLabel: shortIdCounts[shortId] == 1 ? shortId : host.hostId,
                    appState: appState
                )
            }
        }
    }
}
