import java.io.File
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// Local-only settings (never in the repo): apps/android/local.properties, then
// -P<key>=... / environment. `archdesk.server` = default server URL of release
// builds; `archdesk.signing.*` = release keystore (see docs/kb/android.md).
val localProps = Properties().apply {
    val f = rootProject.file("local.properties")
    if (f.exists()) f.inputStream().use { load(it) }
}

fun local(key: String): String? =
    (findProperty(key) as String?)
        ?: localProps.getProperty(key)
        ?: System.getenv(key.uppercase().replace('.', '_'))

android {
    namespace = "app.archdesk"
    compileSdk = 36
    ndkVersion = "27.1.12297006"

    defaultConfig {
        applicationId = "app.archdesk"
        minSdk = 28
        targetSdk = 36
        versionCode = 3
        versionName = "0.2.1"
    }

    // Release signing: only when the owner's keystore is configured locally;
    // otherwise `assembleRelease` gives an unsigned APK.
    val storeFile = local("archdesk.signing.storeFile")
    if (storeFile != null) {
        signingConfigs.create("release") {
            this.storeFile = file(storeFile)
            storePassword = local("archdesk.signing.storePassword")
            keyAlias = local("archdesk.signing.keyAlias")
            keyPassword = local("archdesk.signing.keyPassword")
        }
    }

    buildTypes {
        getByName("debug") {
            // Emulator -> the PC's loopback dev server (docs/kb/android.md).
            buildConfigField("String", "DEFAULT_SERVER", "\"ws://10.0.2.2:8950/ws\"")
            // Per build type (filters of defaultConfig and build types add up).
            ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
        }
        getByName("release") {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Phones only: arm64 (x86_64 is for the emulator, debug builds).
            ndk { abiFilters += listOf("arm64-v8a") }
            val server = local("archdesk.server") ?: ""
            buildConfigField("String", "DEFAULT_SERVER", "\"" + server.replace("\"", "") + "\"")
            signingConfigs.findByName("release")?.let { signingConfig = it }
        }
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets.getByName("main") {
        java.srcDir(layout.buildDirectory.dir("generated/uniffi"))
        jniLibs.srcDir(layout.buildDirectory.dir("rustJniLibs"))
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.08.00")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("androidx.core:core-ktx:1.13.1")
    // UniFFI's Kotlin bindings call the Rust library through JNA.
    implementation("net.java.dev.jna:jna:5.17.0@aar")
    testImplementation("junit:junit:4.12")
}

// ------------------------------------------------------------- Rust core
// crates/mobile -> build/rustJniLibs/<abi>/libarchdesk_mobile.so (cargo-ndk)
// and build/generated/uniffi (Kotlin bindings from that library).

val repoRoot: File = rootProject.projectDir.resolve("../..").canonicalFile
val mobileDir: File = repoRoot.resolve("crates/mobile")
val rustOut: File = layout.buildDirectory.dir("rustJniLibs").get().asFile
val bindingsOut: File = layout.buildDirectory.dir("generated/uniffi").get().asFile
val isWindows = System.getProperty("os.name").lowercase().contains("windows")
val cargo: String = System.getenv("CARGO")
    ?: File(System.getProperty("user.home"), ".cargo/bin/cargo" + if (isWindows) ".exe" else "").path

val cargoNdk by tasks.registering(Exec::class) {
    group = "rust"
    description = "Builds libarchdesk_mobile.so for arm64-v8a and x86_64 (cargo-ndk)."
    workingDir = mobileDir
    environment("ANDROID_NDK_HOME", android.ndkDirectory.absolutePath)
    // Keep local paths (user name, checkout folder) out of the .so: Rust embeds
    // source paths in panic locations. Computed here, nothing local in the repo.
    val home = System.getProperty("user.home")
    val remap = listOf(
        (System.getenv("CARGO_HOME") ?: File(home, ".cargo").path) to "cargo",
        (System.getenv("RUSTUP_HOME") ?: File(home, ".rustup").path) to "rustup",
        repoRoot.path to "archdesk",
    ).filter { !it.first.contains(' ') }
        .joinToString(" ") { "--remap-path-prefix=${it.first}=${it.second}" }
    environment("CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS", remap)
    environment("CARGO_TARGET_X86_64_LINUX_ANDROID_RUSTFLAGS", remap)
    commandLine(
        cargo, "ndk", "-t", "x86_64", "-t", "arm64-v8a", "-P", "28",
        "-o", rustOut.path, "build", "--release",
    )
}

val uniffiBindings by tasks.registering(Exec::class) {
    group = "rust"
    description = "Generates the Kotlin bindings from the built library."
    dependsOn(cargoNdk)
    workingDir = mobileDir
    commandLine(
        cargo, "run", "--release", "--features", "bindgen", "--bin", "uniffi-bindgen", "--",
        "generate", "--library", rustOut.resolve("x86_64/libarchdesk_mobile.so").path,
        "--language", "kotlin", "--out-dir", bindingsOut.path, "--no-format",
    )
}

tasks.named("preBuild") { dependsOn(uniffiBindings) }
