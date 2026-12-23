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
    // Every exchange of the recorded evening (WireTest.kt).
    val recording = layout.buildDirectory.file("conformance/android-phone.jsonl")
    systemProperty("conformance.recording", recording.get().asFile.path)
    outputs.file(recording)
    // Set by gateway-check.ts: run the same client against a real gateway.
    for (name in listOf("url", "cookie", "upstream")) {
        systemProperty("gateway.$name", providers.environmentVariable("EMERALD_GATEWAY_${name.uppercase()}").getOrElse(""))
    }
    testLogging {
        // check.sh runs with -q, which has a set of its own.
        for (log in listOf(this, quiet)) {
            log.events("failed")
            log.exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
        }
    }
}
