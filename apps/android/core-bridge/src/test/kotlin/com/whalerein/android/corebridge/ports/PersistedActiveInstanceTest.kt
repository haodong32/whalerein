package com.whalerein.android.corebridge.ports

import com.whalerein.android.corebridge.appConfigBootstrap
import com.whalerein.android.corebridge.appConfigSetActive
import com.whalerein.android.corebridge.resolvePersistedActiveInstance
import com.whalerein.android.state.core.InstanceId
import java.io.File
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.DisplayName
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir

@DisplayName("AC-26 Android persisted active profile")
class PersistedActiveInstanceTest {
    @TempDir
    lateinit var directory: File

    private val fallback = InstanceId("cloud-production")

    @Test
    @DisplayName("AC-26.persisted-standalone-active-profile-is-resolved")
    fun persistedStandaloneActiveProfileIsResolved() {
        val path = configPath()
        appConfigBootstrap(path)
        appConfigSetActive(path, "standalone")

        assertEquals(
            InstanceId("standalone"),
            resolvePersistedActiveInstance(path, fallback),
        )
    }

    @Test
    @DisplayName("AC-26.missing-config-falls-back-to-the-requested-instance")
    fun missingConfigFallsBackToTheRequestedInstance() {
        val path = File(directory, "absent/app-config.json").absolutePath

        assertEquals(fallback, resolvePersistedActiveInstance(path, fallback))
    }

    @Test
    @DisplayName("AC-26.invalid-config-falls-back-to-the-requested-instance")
    fun invalidConfigFallsBackToTheRequestedInstance() {
        val path = configPath()
        File(path).apply {
            parentFile?.mkdirs()
            writeText("not an app document")
        }

        assertEquals(fallback, resolvePersistedActiveInstance(path, fallback))
    }

    private fun configPath(): String =
        File(directory, "client/app-config.json").apply { parentFile?.mkdirs() }.absolutePath
}
