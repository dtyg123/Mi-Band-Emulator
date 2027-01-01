plugins {
    id("com.android.application")
}

// Only an explicit command-line opt-in may bundle a local firmware tree.
val includeGuest = gradle.startParameter.projectProperties["includeGuest"] == "true"
val rustDir = rootDir.parentFile
val guest = rustDir.parentFile.resolve("guest")
val cargoTarget = rustDir.resolve(providers.environmentVariable("CARGO_TARGET_DIR").getOrElse("target"))
val bridge = cargoTarget.resolve("aarch64-linux-android/release/libn67_android.so")
val staged = layout.buildDirectory.dir("generated/n67").get().asFile
val checkRuntime by tasks.registering {
    doLast {
        require(bridge.isFile) { "Missing Rust JNI library: $bridge" }
        if (includeGuest) {
            for (path in listOf("data/ota/app/vela_ap.bin", "system/font/MiSans-Medium.ttf")) {
                require(guest.resolve(path).isFile) { "Missing guest file: $path" }
            }
        }
    }
}
val stageRuntime by tasks.registering(Sync::class) {
    dependsOn(checkRuntime)
    // Remove stale files even if the inputs are unchanged.
    outputs.upToDateWhen { false }
    from(bridge) { into("jniLibs/arm64-v8a") }
    if (includeGuest) from(guest) {
        include("data/ota/**", "data_seed/**", "system/**")
        exclude("**/*.so")
        into("assets/guest")
    }
    into(staged)
}
tasks.named("preBuild") { dependsOn(stageRuntime) }

android {
    namespace = "com.n67sim.emulator"
    compileSdk = 37

    // Ignore old source-tree copies, including debug/release overlays.
    sourceSets.configureEach {
        assets.directories.clear()
        jniLibs.directories.clear()
        resources.directories.clear()
        if (name == "main") {
            if (includeGuest) assets.directories.add(staged.resolve("assets").absolutePath)
            jniLibs.directories.add(staged.resolve("jniLibs").absolutePath)
        }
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
