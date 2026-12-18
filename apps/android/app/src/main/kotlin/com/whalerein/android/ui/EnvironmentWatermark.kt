package com.whalerein.android.ui

import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.unit.dp
import com.whalerein.android.R
import java.util.Locale

/**
 * Persistent, non-blocking badge for a non-production Cloud environment.
 *
 * Only composed when [com.whalerein.android.BuildConfig.ENABLE_DEV_TOOLS] is
 * compiled in, so production builds never show it. The active environment is
 * resolved from the graph's developer port by the caller.
 */
@Composable
fun EnvironmentWatermark(
    environment: String,
    modifier: Modifier = Modifier,
) {
    val label = when (environment) {
        "production" -> return
        "staging" -> stringResource(R.string.access_environment_watermark_staging)
        "local" -> stringResource(R.string.access_environment_watermark_local)
        else -> environment.uppercase(Locale.ROOT)
    }
    val description = stringResource(R.string.access_environment_watermark_description, label)
    Surface(
        modifier = modifier
            .statusBarsPadding()
            .padding(8.dp)
            .clearAndSetSemantics { contentDescription = description },
        color = MaterialTheme.colorScheme.tertiaryContainer,
        contentColor = MaterialTheme.colorScheme.onTertiaryContainer,
        shape = MaterialTheme.shapes.small,
        tonalElevation = 2.dp,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
        )
    }
}
