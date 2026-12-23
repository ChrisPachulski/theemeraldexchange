plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// Build-time knobs, all optional (-P, or ~/.gradle/gradle.properties):
//   emeraldPhoneApplicationId  the store identity. The default is a placeholder;
//                              choose the real one before the first release,
//                              because it can never change afterwards.
//   emeraldKeystore / emeraldKeystorePassword / emeraldKeyAlias / emeraldKeyPassword
//                              release signing; keep them out of the repository.
val appId = providers.gradleProperty("emeraldPhoneApplicationId").getOrElse("com.example.emerald.phone")
val keystore = providers.gradleProperty("emeraldKeystore").orNull

// One version for every client: the repository's package.json.
val repoVersion = Regex("\"version\"\\s*:\\s*\"([^\"]+)\"")
    .find(rootDir.resolve("../../package.json").readText())!!.groupValues[1]
val (major, minor, patch) = repoVersion.split('.', '-').take(3).map(String::toInt)

android {
    namespace = "exchange.emerald.phone"
    compileSdk = 35

    defaultConfig {
        applicationId = appId
        minSdk = 26 // picture-in-picture
        targetSdk = 35
        versionCode = major * 10000 + minor * 100 + patch
        versionName = repoVersion
    }
    buildFeatures {
        compose = true
        buildConfig = true
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlin {
        compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) }
    }
    signingConfigs {
        if (keystore != null) {
            create("release") {
                storeFile = file(keystore)
                storePassword = providers.gradleProperty("emeraldKeystorePassword").get()
                keyAlias = providers.gradleProperty("emeraldKeyAlias").get()
                keyPassword = providers.gradleProperty("emeraldKeyPassword").get()
            }
        }
    }
    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            if (keystore != null) signingConfig = signingConfigs.getByName("release")
        }
    }
    packaging { resources.excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    lint {
        // Version bumps are a decision (compileSdk, AGP and Gradle move together).
        disable += listOf("GradleDependency", "AndroidGradlePluginVersion", "OldTargetApi")
    }
    // The fake server lives in :core so both modules test against one.
    sourceSets["test"].kotlin.srcDir("../core/src/shared/kotlin")
    testOptions {
        unitTests {
            isIncludeAndroidResources = true
            all {
                it.maxHeapSize = "1536m"
                it.systemProperty("robolectric.pixelCopyRenderMode", "hardware")
                it.systemProperty("roborazzi.test.record", "true")
                it.systemProperty("shots.dir", rootDir.resolve("screenshots").path)
                it.systemProperty("repo.root", rootDir.resolve("../..").canonicalPath)
            }
        }
    }
}

dependencies {
    implementation(project(":core"))
    implementation(platform("androidx.compose:compose-bom:2025.08.01"))
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.9.4")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.9.4")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")

    val media3 = "1.8.0"
    implementation("androidx.media3:media3-exoplayer:$media3")
    implementation("androidx.media3:media3-exoplayer-hls:$media3")
    implementation("androidx.media3:media3-datasource-okhttp:$media3")
    implementation("androidx.media3:media3-session:$media3")
    implementation("androidx.media3:media3-ui:$media3")

    val coil = "3.3.0"
    implementation("io.coil-kt.coil3:coil-compose:$coil")
    implementation("io.coil-kt.coil3:coil-network-okhttp:$coil")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.16")
    testImplementation("androidx.test.ext:junit:1.2.1")
    testImplementation("androidx.compose.ui:ui-test-junit4")
    testImplementation("com.squareup.okhttp3:mockwebserver:4.12.0")
    val roborazzi = "1.50.0"
    testImplementation("io.github.takahirom.roborazzi:roborazzi:$roborazzi")
    testImplementation("io.github.takahirom.roborazzi:roborazzi-compose:$roborazzi")
    debugImplementation("androidx.compose.ui:ui-test-manifest")
}
