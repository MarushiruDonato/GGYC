import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

val workspace = rootDir.parentFile
val workspaceVersion = Regex("""(?m)^version\s*=\s*"([^"]+)"""")
    .find(workspace.resolve("Cargo.toml").readText())!!.groupValues[1]
// 构建号由版本号算出，0.2.0 是 200。次版本号和修订号都不能超过 99，否则新版的构建号可能不比旧版大。
val workspaceVersionCode = workspaceVersion.split(".").map(String::toInt).let { (major, minor, patch) ->
    require(minor < 100 && patch < 100) { "版本号 $workspaceVersion 的次版本号或修订号超过 99" }
    major * 10000 + minor * 100 + patch
}
val nativeAbis = providers.gradleProperty("ggyc.abis")
    .orElse("arm64-v8a,x86_64").get().split(",").distinct()
require(nativeAbis.all { it in listOf("arm64-v8a", "x86_64") })

// 正式签名从环境变量或 android/keystore.properties 读取，都没有时发布包不签名。
// 密钥库是 PKCS12，里面的密钥与密钥库共用一个密码，别名固定为 ggyc。
val keystore = Properties().apply {
    rootDir.resolve("keystore.properties").takeIf { it.exists() }?.inputStream()?.use(::load)
}
fun signingValue(variable: String, property: String): String? =
    providers.environmentVariable(variable).orNull?.takeIf { it.isNotEmpty() } ?: keystore.getProperty(property)
val keystoreFile = signingValue("GGYC_KEYSTORE", "storeFile")

android {
    namespace = "io.ggyc.android"
    compileSdk = 36
    ndkVersion = "30.0.16248370"

    defaultConfig {
        applicationId = "io.ggyc.android"
        minSdk = 26
        targetSdk = 36
        versionCode = workspaceVersionCode
        versionName = workspaceVersion
        ndk { abiFilters += nativeAbis }
        testInstrumentationRunner = "io.ggyc.android.TestRunner"
    }
    if (keystoreFile != null) {
        signingConfigs.create("release") {
            storeFile = rootDir.resolve(keystoreFile)
            storePassword = requireNotNull(signingValue("GGYC_KEYSTORE_PASSWORD", "storePassword")) { "缺少密钥库密码" }
            keyAlias = "ggyc"
            keyPassword = storePassword
        }
        buildTypes.getByName("release").signingConfig = signingConfigs.getByName("release")
    }
    buildFeatures {
        compose = true
        buildConfig = true
    }
    // iroh 已静态链接进主库，不再打包它另行产出的独立 FFI 库。
    packaging.jniLibs.excludes += setOf("**/libiroh.so", "**/libiroh_relay.so")
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

// 仅打包时才需要 NDK。无需把 .so 拷进源码树，切换 ABI 也不会混入旧文件。
val ndkPath = androidComponents.sdkComponents.ndkDirectory
abstract class BuildRust : Exec() {
    @get:OutputDirectory abstract val jniLibs: DirectoryProperty
}
androidComponents.onVariants { variant ->
    val buildRust = tasks.register<BuildRust>("buildRust" + variant.name.replaceFirstChar { it.uppercase() }) {
        workingDir(workspace)
        inputs.files(workspace.resolve("Cargo.lock"), workspace.resolve("Cargo.toml"),
            workspace.resolve("rust-toolchain.toml"), workspace.resolve(".cargo/config.toml"))
        listOf("android/native", "diag", "file-session", "file-transfer", "netsim", "peerlink", "stream-client", "stream-proto").forEach { dir ->
            inputs.files(fileTree(workspace.resolve(dir)) { include("Cargo.toml", "src/**/*.rs") })
        }
        inputs.property("abis", nativeAbis)
        inputs.property("ndkVersion", android.ndkVersion.orEmpty())
        val targets = nativeAbis.flatMap { listOf("-t", it) }
        executable = "cargo"
        doFirst {
            args(listOf("ndk", "-P", "26", "-o", jniLibs.get().asFile.absolutePath) +
                targets + listOf("build", "--locked", "--release", "-p", "ggyc-android"))
            environment("ANDROID_NDK_HOME", ndkPath.get().asFile.absolutePath)
            environment("CARGO_PROFILE_RELEASE_STRIP", "debuginfo")
        }
    }
    variant.sources.jniLibs?.addGeneratedSourceDirectory(buildRust, BuildRust::jniLibs)
}

// 与 reqwest 使用的 Android 系统证书校验组件严格同版。
val verifierVersion = Regex("""name = "rustls-platform-verifier-android"\s+version = "([^"]+)"""")
    .find(workspace.resolve("Cargo.lock").readText())!!.groupValues[1]
dependencies {
    implementation("org.rustls:rustls-platform-verifier:$verifierVersion")
    implementation(platform("androidx.compose:compose-bom:2026.02.01"))
    implementation("androidx.activity:activity-compose:1.12.2")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.10.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517")
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation(platform("androidx.compose:compose-bom:2026.02.01"))
    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
}
