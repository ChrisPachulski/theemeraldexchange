// The phone app. See README.md.
//   :core  pure Kotlin/JVM: API client, models, state machines, maths
//   :app   Android: Compose UI, ExoPlayer, Keystore
plugins {
    // AGP 8.13 is the newest line that runs on Gradle 8.14 (AGP 9 needs Gradle 9),
    // and compileSdk 35 caps the AndroidX versions below.
    id("com.android.application") version "8.13.0" apply false
    id("org.jetbrains.kotlin.android") version "2.2.20" apply false
    id("org.jetbrains.kotlin.jvm") version "2.2.20" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.2.20" apply false
    id("org.jetbrains.kotlin.plugin.serialization") version "2.2.20" apply false
}
