plugins {
    id("org.jetbrains.kotlin.jvm")
    id("org.jetbrains.kotlin.plugin.serialization")
}

kotlin {
    compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) }
}
java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
}

dependencies {
    api("com.squareup.okhttp3:okhttp:4.12.0")
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
    api("org.jetbrains.kotlinx:kotlinx-serialization-json:1.9.0")
    testImplementation("junit:junit:4.13.2")
    testImplementation("com.squareup.okhttp3:mockwebserver:4.12.0")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.10.2")
}

// The fake server is shared with :app's tests.
sourceSets["test"].kotlin.srcDir("src/shared/kotlin")

tasks.test {
    maxHeapSize = "512m"
    systemProperty("repo.root", rootDir.resolve("../..").canonicalPath)
    // The recording contract/tools/conformance.ts `client` mode reads.
    val recording = layout.buildDirectory.file("conformance/android-phone.jsonl")
    systemProperty("conformance.recording", recording.get().asFile.path)
    outputs.file(recording)
    // Set by integration.sh: replay the same client against a real gateway.
    systemProperty("gateway.url", providers.environmentVariable("EMERALD_GATEWAY_URL").getOrElse(""))
    systemProperty("gateway.cookie", providers.environmentVariable("EMERALD_GATEWAY_COOKIE").getOrElse(""))
    testLogging { events("failed"); exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL }
}
