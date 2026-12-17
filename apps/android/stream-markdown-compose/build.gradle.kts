import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    alias(libs.plugins.android.library)
    alias(libs.plugins.kotlin.compose)
}

// This module is an independently publishable Jetpack Compose renderer for the
// StreamMarkdown Rust IR. It must stay free of WhaleRein application modules and
// artifacts: parsing/highlighting is injected by the host through
// `MarkdownParser`, theming and copy come from the host through
// `StreamMarkdownTheme` / `StreamMarkdownConfig`. Only Compose, Kotlin and the
// Android framework are dependencies.
android {
    namespace = "com.whalerein.streammarkdown"
    compileSdk = 37
    compileSdkMinor = 2

    defaultConfig {
        minSdk = 31
        consumerProguardFiles("consumer-rules.pro")
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }

    testOptions {
        // Pure JVM unit tests never touch a device and need no Android resources.
        unitTests.isReturnDefaultValues = true
    }

    lint {
        // Release lint runs as its own explicit gate in the host app; packaging
        // must not depend on it (see the AGP 9.5.2 lint-vital crash note in
        // apps/android/app/build.gradle.kts).
        checkReleaseBuilds = false
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
        allWarningsAsErrors.set(true)
    }
}

dependencies {
    // Public composables expose Compose types, so consumers need these on their
    // own compile classpath.
    api(platform(libs.androidx.compose.bom))
    api(libs.androidx.compose.ui)
    api(libs.androidx.compose.foundation)
    api(libs.androidx.compose.material3)
    // Parsing is offloaded from the main thread (see ui/StreamMarkdown.kt), so the
    // module uses kotlinx.coroutines directly. No WhaleRein artifact is involved.
    implementation(libs.kotlinx.coroutines.core)

    testImplementation(libs.junit.jupiter)
    testRuntimeOnly(libs.junit.platform.launcher)
}

tasks.withType<Test>().configureEach {
    useJUnitPlatform()
    testLogging {
        events("passed", "skipped", "failed")
        // The benchmark-style regression tests print one measurement line per
        // check so an acceptance run can quote real numbers from the console.
        showStandardStreams = true
    }
}
