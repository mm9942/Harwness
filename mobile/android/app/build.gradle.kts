import com.android.build.api.artifact.SingleArtifact
import groovy.json.JsonSlurper
import java.io.InputStream
import java.io.RandomAccessFile
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.zip.ZipEntry
import java.util.zip.ZipFile
import java.security.MessageDigest
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

// Firebase (Updates und optionale DoD-Hinweise) nur mit lokaler google-services.json.
if (file("google-services.json").isFile) apply(plugin = "com.google.gms.google-services")

// One explicit setting for both Cargo and Gradle. A normal build is unchanged.
val localUia = when (providers.environmentVariable("HARW_LOCAL_UIA").orNull) {
    null, "", "0" -> false
    "1" -> true
    else -> throw GradleException("HARW_LOCAL_UIA must be 0 or 1.")
}

// Independent release-channel pin. Absence leaves the native resource route
// installed. A partial configuration must stop the build.
val onboardingPin = providers.environmentVariable("HARW_ONBOARDING_RELEASE").orNull
val onboardingManifest = providers.environmentVariable("HARW_ONBOARDING_MANIFEST").orNull
val onboardingSignature = providers.environmentVariable("HARW_ONBOARDING_SIGNATURE").orNull
check((onboardingPin == null && onboardingManifest == null && onboardingSignature == null) ||
    (onboardingSignature?.matches(Regex("[0-9a-f]{6618}")) == true &&
    (onboardingPin?.matches(Regex("[0-9a-f]{64}")) == true &&
        onboardingManifest?.let { it.toByteArray().size in 1..65536 } == true))) {
    "HARW_ONBOARDING_RELEASE, HARW_ONBOARDING_SIGNATURE and HARW_ONBOARDING_MANIFEST must be supplied together"
}

val pairedOwner = when (providers.environmentVariable("HARW_PAIRED_APP_OWNER").orNull) {
    null, "", "0" -> false
    "1" -> true
    else -> throw GradleException("HARW_PAIRED_APP_OWNER must be 0 or 1.")
}

val requireOwner = when (providers.environmentVariable("HARW_REQUIRE_OWNER").orNull) {
    null, "0" -> false
    "1" -> true
    else -> throw GradleException("HARW_REQUIRE_OWNER must be 0 or 1.")
}

fun sha256Of(input: InputStream): String {
    val sha = MessageDigest.getInstance("SHA-256")
    val bytes = ByteArray(65536)
    while (true) {
        val n = input.read(bytes)
        if (n < 0) break
        sha.update(bytes, 0, n)
    }
    return sha.digest().joinToString("") { "%02x".format(it.toInt() and 255) }
}

fun File.ownerDigest() = inputStream().use { sha256Of(it) }

fun verifyOwnerElf(file: File) = RandomAccessFile(file, "r").use { elf ->
    fun read(offset: Long, size: Int): ByteBuffer {
        check(offset >= 0 && offset <= elf.length() - size)
        val bytes = ByteArray(size)
        elf.seek(offset)
        elf.readFully(bytes)
        return ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
    }
    val header = read(0, 64)
    check(header.getInt(0) == 0x464c457f && header.get(4).toInt() == 2 &&
        header.get(5).toInt() == 1 && header.get(6).toInt() == 1 &&
        header.getShort(16).toInt() == 3 && header.getShort(18).toInt() == 183 &&
        header.getInt(20) == 1 && header.getShort(52).toInt() == 64)
    val start = header.getLong(32)
    val count = header.getShort(56).toInt() and 0xffff
    check(header.getShort(54).toInt() == 56 && count in 1..65534 &&
        start >= 64 && start <= elf.length() - count * 56L)
    var loads = 0
    repeat(count) { index ->
        val ph = read(start + index * 56L, 56)
        if (ph.getInt(0) == 1) {
            val offset = ph.getLong(8)
            val address = ph.getLong(16)
            val filesz = ph.getLong(32)
            val memsz = ph.getLong(40)
            val align = ph.getLong(48)
            check(offset >= 0 && address >= 0 && filesz >= 0 && memsz >= filesz &&
                offset <= elf.length() - filesz && address <= Long.MAX_VALUE - memsz &&
                align >= 16384 && (align and (align - 1)) == 0L &&
                (address and (align - 1)) == (offset and (align - 1))) {
                "Invalid ARM64 PT_LOAD or alignment below 16 KiB"
            }
            loads++
        }
    }
    check(loads > 0)
}

// A consistency check over owner-produced artifacts, never enrollment evidence.
fun verifyOwnerSet(generated: File, cargoLock: File, enabled: Boolean): String? {
    val record = generated.resolve("harw-native-provenance.json")
    val paired = generated.resolve("uniffi/uniffi/harw_app_paired_ffi/harw_app_paired_ffi.kt")
    check(enabled == paired.isFile) { "Paired Kotlin feature mismatch" }
    if (!enabled && !requireOwner && !record.exists()) return null
    val meta = JsonSlurper().parse(record) as Map<*, *>
    val features = meta["cargoFeatures"] as List<*>
    check(("paired-app-owner" in features) == enabled &&
        meta.containsKey("pairedBindingsSha256") == enabled)
    if (!enabled && !requireOwner) return null
    if (requireOwner) {
        val pin = providers.environmentVariable("HARW_OWNER_REVISION").orNull
        val source = meta["source"] as Map<*, *>
        check(pin != null && pin.matches(Regex("[0-9a-f]{40}")) &&
            source["commit"] == pin && source["dirty"] == false)
        val expected = buildList {
            addAll(listOf("local-llama", "android-vpn", "fleet-hub-publisher"))
            if (localUia) add("vault-uia-chat")
            if (enabled) add("paired-app-owner")
        }
        check(meta["defaultCargoFeatures"] == true && features == expected)
    }
    check(meta["abi"] == "arm64-v8a" && meta["cargoLockSha256"] == cargoLock.ownerDigest())
    val library = generated.resolve("jniLibs/arm64-v8a/libharw_mobile_ffi.so")
    val digest = library.ownerDigest()
    check(meta["librarySha256"] == digest)
    verifyOwnerElf(library)
    fun binding(file: File, name: String, field: String) {
        check(file.isFile && file.ownerDigest() == meta[field])
        val code = file.readText()
        check(code.lineSequence().any { it.trim() == "package uniffi.$name" } &&
            code.lineSequence().any { it.trim() == "return \"harw_mobile_ffi\"" }) {
            "Unexpected UniFFI namespace or owner library"
        }
    }
    binding(generated.resolve("uniffi/uniffi/harw_mobile_ffi/harw_mobile_ffi.kt"),
        "harw_mobile_ffi", "bindingsSha256")
    if (enabled) binding(paired, "harw_app_paired_ffi", "pairedBindingsSha256")
    return digest
}

val ownerLock = rootProject.file("../rust/Cargo.lock")
val ownerGenerated = layout.buildDirectory.dir("generated")

val uniffiSources = layout.buildDirectory.dir("generated/uniffi")
val mobileLibraries = layout.buildDirectory.dir("generated/jniLibs")

// Stable signing from a local, uncommitted properties file. This build never creates a key.
val localProperties = Properties().apply {
    val file = rootProject.file("local.properties")
    if (file.isFile) file.inputStream().use { load(it) }
}
val signingConfigPath: String? =
    (System.getenv("HARW_SIGNING_CONFIG") ?: localProperties.getProperty("harw.signing.config"))
        ?.takeIf { it.isNotBlank() }

val signingProps: Properties? = signingConfigPath?.let { path ->
    val cfg = File(path)
    if (!cfg.isAbsolute || !cfg.isFile) {
        throw GradleException("harw signing config incomplete: file")
    }
    Properties().apply { cfg.inputStream().use { load(it) } }
}
val repoRoot = rootProject.rootDir.parentFile.parentFile.canonicalFile
val signingStoreFile: File? = signingProps?.let { props ->
    for (key in listOf("storeFile", "storePassword", "keyAlias", "keyPassword")) {
        if (props.getProperty(key).isNullOrBlank()) {
            throw GradleException("harw signing config incomplete: $key")
        }
    }
    val store = File(props.getProperty("storeFile").trim())
    if (!store.isAbsolute || !store.isFile) {
        throw GradleException("harw signing config incomplete: storeFile")
    }
    if (store.canonicalFile.toPath().startsWith(repoRoot.toPath())) {
        throw GradleException("harw signing config invalid: storeFile must be outside the repository")
    }
    store.canonicalFile
}
val signDebugWithStableKey = signingProps?.getProperty("signDebug")?.trim() != "false"

android {
    namespace = "dev.harw.mobile"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    ndkVersion = "28.2.13676358"

    defaultConfig {
        buildConfigField("boolean", "LOCAL_UIA", localUia.toString())
        buildConfigField("String", "ONBOARDING_RELEASE", "\"${onboardingPin.orEmpty()}\"")
        applicationId = "dev.harw.mobile"
        manifestPlaceholders["pairedOwnerEnabled"] = pairedOwner.toString()
        minSdk = 28
        targetSdk = 37
        versionCode = 81
        versionName = "0.4.20-beta.20"
        ndk { abiFilters += "arm64-v8a" }
    }

    buildFeatures { compose = true; buildConfig = true }
    testOptions.unitTests.isIncludeAndroidResources = true

    val harwStable = if (signingProps != null && signingStoreFile != null) {
        signingConfigs.create("harwStable") {
            storeFile = signingStoreFile
            storePassword = signingProps.getProperty("storePassword").trim()
            keyAlias = signingProps.getProperty("keyAlias").trim()
            keyPassword = signingProps.getProperty("keyPassword").trim()
        }
    } else {
        null
    }

    buildTypes {
        if (harwStable != null && signDebugWithStableKey) {
            debug { signingConfig = harwStable }
        }
        release {
            if (harwStable != null) signingConfig = harwStable
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets.named("main") {
        // Prepared by the native build script before Gradle runs.
        if (pairedOwner) kotlin.directories.add(file("src/pairedOwner/kotlin").absolutePath)
        kotlin.directories.add(uniffiSources.get().asFile.absolutePath)
        jniLibs.directories.add(mobileLibraries.get().asFile.absolutePath)
    }

    packaging {
        jniLibs {
            useLegacyPackaging = false
            // Preserve the exact post-link bytes bound to both namespaces.
            if (pairedOwner || requireOwner) keepDebugSymbols += "**/libharw_mobile_ffi.so"
        }
        resources { excludes += "/META-INF/{AL2.0,LGPL2.1}" }
    }
}

dependencies {
    implementation(libs.kotlinx.coroutines.android)
    implementation("androidx.core:core-ktx:1.19.1")
    implementation(libs.androidx.activity.compose)
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.0")
    implementation(platform("androidx.compose:compose-bom:2026.11.01"))
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("net.java.dev.jna:jna:5.19.1@aar")
    implementation("com.google.code.gson:gson:2.11.0")
    implementation(platform("com.google.firebase:firebase-bom:35.2.0"))
    implementation("com.google.firebase:firebase-messaging")
    implementation("com.google.android.gms:play-services-tasks:18.4.0")
    implementation("com.google.zxing:core:3.5.4")
    implementation(libs.androidx.camera.core)
    implementation(libs.androidx.camera.camera2)
    implementation(libs.androidx.camera.lifecycle)
    implementation(libs.androidx.camera.view)

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.18.1")
    testImplementation("androidx.compose.ui:ui-test-junit4")
    debugImplementation("androidx.compose.ui:ui-test-manifest")
}

val verifyMobileBridge = tasks.register("verifyMobileBridge") {
    doLast {
        verifyOwnerSet(ownerGenerated.get().asFile, ownerLock, pairedOwner)
        check(uniffiSources.get().asFile.walkTopDown().any { it.isFile && it.extension == "kt" }) {
            "Generate the Rust UniFFI binding before building Harw Android."
        }
        val library = mobileLibraries.get().file("arm64-v8a/libharw_mobile_ffi.so").asFile
        check(library.isFile) { "Build the arm64 Rust library before building Harw Android." }
        val marker = layout.buildDirectory.file("generated/harw-local-uia").get().asFile
        if (localUia) {
            check(marker.isFile && marker.length() == 83L) {
                "Build the opted-in native bridge with HARW_LOCAL_UIA=1 (do not reuse a default library)."
            }
            val digest = MessageDigest.getInstance("SHA-256")
            library.inputStream().use { input ->
                val buf = ByteArray(64 * 1024)
                var size = input.read(buf)
                while (size != -1) {
                    digest.update(buf, 0, size)
                    size = input.read(buf)
                }
            }
            val sha = digest.digest().joinToString("") { "%02x".format(it.toInt() and 0xff) }
            check(marker.readText() == "harw-local-uia-v2 $sha\n") {
                "Local UIA bridge changed since native verification; rebuild with HARW_LOCAL_UIA=1."
            }
        } else {
            check(!marker.exists()) {
                "The generated native bridge is opted into Local UIA; rebuild with HARW_LOCAL_UIA=0."
            }
        }
    }
}
tasks.named("preBuild") { dependsOn(verifyMobileBridge) }

// Read the final packaged bytes, after AGP's strip/merge pipeline. The release
// verifier separately runs zipalign -c -P 16 and checks every packaged ELF.
if (pairedOwner || requireOwner) androidComponents.onVariants { variant ->
    val namePart = variant.name.replaceFirstChar { it.uppercaseChar() }
    val apkFolder = variant.artifacts.get(SingleArtifact.APK)
    val inspect = tasks.register("verify${namePart}PairedApk") {
        inputs.dir(apkFolder)
        doLast {
            val expected = checkNotNull(verifyOwnerSet(ownerGenerated.get().asFile, ownerLock, pairedOwner))
            val apks = apkFolder.get().asFile.walkTopDown().filter { it.extension == "apk" }.toList()
            check(apks.isNotEmpty())
            for (apk in apks) ZipFile(apk).use { zip ->
                val lib = zip.entries().asSequence().filter {
                    it.name == "lib/arm64-v8a/libharw_mobile_ffi.so"
                }.single()
                check(lib.method == ZipEntry.STORED &&
                    zip.getInputStream(lib).use { sha256Of(it) } == expected) {
                    "APK owner bytes differ from the 16 KiB-verified staged library"
                }
            }
        }
    }
    tasks.matching { it.name == "assemble$namePart" }.configureEach { dependsOn(inspect) }
}
