plugins {
    id("com.android.application")
}

// Keep local firmware and libraries out of the Android source tree. Sync also
// removes stale entries when a different guest tree is used for a later build.
val rustDir = rootDir.parentFile
val guest = rustDir.parentFile.resolve("guest")
val unicorn = rustDir.resolve("vendor/arm64-v8a/libunicorn.so")
val cargoTarget = rustDir.resolve(providers.environmentVariable("CARGO_TARGET_DIR").getOrElse("target"))
val bridge = cargoTarget.resolve("aarch64-linux-android/release/libn67_android.so")
val staged = layout.buildDirectory.dir("generated/n67").get().asFile
val runtimeFiles = listOf(guest.resolve("data/ota/app/vela_ap.bin"),
    guest.resolve("system/font/MiSans-Medium.ttf"), unicorn, bridge)
val checkRuntime by tasks.registering {
    doLast {
        runtimeFiles.forEach { require(it.isFile) { "Missing runtime file: $it. See README.md." } }
    }
}
val stageRuntime by tasks.registering(Sync::class) {
    dependsOn(checkRuntime)
    from(guest) { into("assets/guest") }
    from(unicorn) { into("assets") }
    from(bridge) { into("jniLibs/arm64-v8a") }
    into(staged)
}
tasks.named("preBuild") { dependsOn(stageRuntime) }

android {
    namespace = "com.n67sim.emulator"
    compileSdk = 37

    sourceSets.getByName("main") {
        assets.directories.add(staged.resolve("assets").absolutePath)
        jniLibs.directories.add(staged.resolve("jniLibs").absolutePath)
    }

    defaultConfig {
        applicationId = "com.n67sim.emulator"
        // Rust core targets android-24 (NDK), the shell only uses platform APIs.
        minSdk = 24
        targetSdk = 34
        versionCode = 1
        versionName = "1.0.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlin {
        compilerOptions {
            jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
        }
    }
}

dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
