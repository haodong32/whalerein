package com.whalerein.android.ui.access

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import com.whalerein.android.BuildConfig
import com.whalerein.android.R
import com.whalerein.android.platform.ActivityPlatform
import com.whalerein.android.state.access.DebugCloudEnvironmentPort
import com.whalerein.android.state.core.Outcome
import kotlinx.coroutines.launch

/**
 * Compile-time build provenance rendered by the developer-tools section.
 *
 * Every value comes from `BuildConfig`; git metadata falls back to `unknown`
 * when the checkout cannot supply it, so rendering never fails.
 */
data class DeveloperBuildMetadata(
    val version: String,
    val channel: String,
    val buildType: String,
    val applicationId: String,
    val gitCommit: String,
    val gitBranch: String,
    val buildTime: String,
    val devToolsEnabled: Boolean,
) {
    companion object {
        fun current(): DeveloperBuildMetadata = DeveloperBuildMetadata(
            version = BuildConfig.APP_VERSION,
            channel = BuildConfig.BUILD_CHANNEL,
            buildType = BuildConfig.BUILD_TYPE,
            applicationId = BuildConfig.APPLICATION_ID,
            gitCommit = BuildConfig.GIT_COMMIT,
            gitBranch = BuildConfig.GIT_BRANCH,
            buildTime = BuildConfig.BUILD_TIME,
            devToolsEnabled = BuildConfig.ENABLE_DEV_TOOLS,
        )
    }
}

/**
 * Developer-only surface: build metadata plus the official Cloud environment
 * switch for the active profile.
 *
 * Hosted only from call sites gated by [BuildConfig.ENABLE_DEV_TOOLS]; the
 * default (fail-closed) build type never composes it. Applying an environment
 * restarts the app graph, so the note stays visible next to the switch.
 */
@Composable
fun DeveloperToolsPanel(
    debugEnvironment: DebugCloudEnvironmentPort,
    platform: ActivityPlatform?,
    onRestartGraph: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val metadata = remember { DeveloperBuildMetadata.current() }
    val initialEnvironment = remember {
        runCatching { debugEnvironment.current() }.getOrNull() ?: "production"
    }
    var selectedEnvironment by remember { mutableStateOf(initialEnvironment) }
    var developmentCaPem by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()
    // Resolved during composition so the coroutine bodies below never call a
    // composable function from a non-composable scope.
    val caRequiredMessage = stringResource(R.string.access_debug_ca_required)
    val cancelledMessage = stringResource(R.string.access_developer_environment_cancelled)

    Card(modifier = modifier.fillMaxWidth()) {
        Column(
            modifier = Modifier.padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = stringResource(R.string.access_developer_tools_title),
                style = MaterialTheme.typography.titleSmall,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_version),
                value = metadata.version,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_channel),
                value = metadata.channel,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_build_type),
                value = metadata.buildType,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_application_id),
                value = metadata.applicationId,
                monospace = true,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_git_commit),
                value = metadata.gitCommit,
                monospace = true,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_git_branch),
                value = metadata.gitBranch,
                monospace = true,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_build_time),
                value = metadata.buildTime,
                monospace = true,
            )
            MetadataRow(
                label = stringResource(R.string.access_developer_dev_tools),
                value = stringResource(
                    if (metadata.devToolsEnabled) {
                        R.string.access_developer_enabled
                    } else {
                        R.string.access_developer_disabled
                    },
                ),
            )
            DebugEnvironmentPicker(
                current = selectedEnvironment,
                hasCa = developmentCaPem != null,
                busy = busy,
                error = error,
                onSelect = {
                    selectedEnvironment = it
                    error = null
                },
                onChooseCa = {
                    scope.launch {
                        developmentCaPem = platform?.documents?.openPem()
                        if (developmentCaPem == null) {
                            error = caRequiredMessage
                        }
                    }
                },
                onApply = {
                    scope.launch {
                        busy = true
                        error = null
                        when (val result = debugEnvironment.apply(selectedEnvironment, developmentCaPem)) {
                            is Outcome.Success -> onRestartGraph()
                            is Outcome.Failure -> error = result.failure.message
                            is Outcome.Unconfirmed -> error = result.failure.message
                            Outcome.Cancelled -> error = cancelledMessage
                        }
                        busy = false
                    }
                },
            )
            Text(
                text = stringResource(R.string.access_developer_tools_note),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun MetadataRow(
    label: String,
    value: String,
    monospace: Boolean = false,
) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Text(
            text = value,
            style = MaterialTheme.typography.bodySmall,
            fontFamily = if (monospace) FontFamily.Monospace else null,
        )
    }
}
