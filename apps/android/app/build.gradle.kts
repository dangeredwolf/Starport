import java.util.Properties
import javax.inject.Inject

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.kotlin.serialization)
}

val repository = rootDir.resolve("../..")
val minimum = 30

android {
    namespace = "com.dangeredwolf.starport"
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }
    ndkVersion = "28.2.13676358"

    defaultConfig {
        applicationId = "com.dangeredwolf.starport"
        minSdk = minimum
        targetSdk = 37
        versionCode = 2
        versionName = "1.1.0"
        // JNA has more, but without the core that is of no use.
        ndk.abiFilters += listOf("arm64-v8a", "x86_64")
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    val signingFile = rootDir.resolve("signing.properties")
    if (signingFile.exists()) {
        val settings = Properties().apply { signingFile.inputStream().use(::load) }
        fun requiredSetting(name: String) = settings.getProperty(name)?.takeIf { it.isNotBlank() }
            ?: throw GradleException("Missing or blank $name in signing.properties")

        signingConfigs.create("own") {
            storeFile = rootDir.resolve(requiredSetting("storeFile"))
            storePassword = requiredSetting("storePassword")
            keyAlias = requiredSetting("keyAlias")
            keyPassword = requiredSetting("keyPassword")
        }
    } else if (providers.gradleProperty("requireReleaseSigning").isPresent) {
        throw GradleException("Release signing requires apps/android/signing.properties")
    }

    buildTypes {
        debug {
            // With accents, or from right to left. Shows what cannot be translated yet.
            isPseudoLocalesEnabled = true
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.findByName("own")
        }
    }

    buildFeatures {
        buildConfig = true
        compose = true
    }

    packaging.resources.excludes += "/META-INF/{AL2.0,LGPL2.1}"

    // Cases that all apps have in common.
    sourceSets["androidTest"].assets.directories += repository.resolve("tests").path

    androidResources {
        // Lets the user choose one of the languages that there are translations for in the system's settings.
        generateLocaleConfig = true
    }

    lint {
        // What is not translated yet is in English.
        warning += "MissingTranslation"
    }
}

kotlin {
    jvmToolchain(21)
    compilerOptions {
        optIn.addAll(
            "androidx.compose.material3.ExperimentalMaterial3Api",
            "androidx.compose.material3.ExperimentalMaterial3ExpressiveApi",
            "androidx.compose.material3.adaptive.ExperimentalMaterial3AdaptiveApi",
        )
    }
}

dependencies {
    implementation(platform(libs.compose.bom))
    implementation(libs.activity.compose)
    implementation(libs.compose.foundation)
    implementation(libs.compose.material)
    implementation(libs.compose.adaptive)
    implementation(libs.compose.adaptive.layout)
    implementation(libs.compose.adaptive.navigation)
    implementation(libs.compose.ui)
    implementation(libs.core)
    implementation(libs.coroutines)
    implementation(libs.lifecycle.compose)
    implementation(libs.lifecycle.navigation)
    implementation(libs.lifecycle.process)
    implementation(libs.lifecycle.viewmodel)
    implementation(libs.navigation.runtime)
    implementation(libs.navigation.ui)
    implementation(libs.rustls.verifier)
    implementation(libs.serialization)
    implementation(libs.splashscreen)
    implementation(libs.work)
    implementation(libs.jna) { artifact { type = "aar" } }

    testImplementation(libs.junit)
    androidTestImplementation(platform(libs.compose.bom))
    androidTestImplementation(libs.test.compose)
    androidTestImplementation(libs.test.espresso)
    androidTestImplementation(libs.test.junit)
    androidTestImplementation(libs.test.runner)
    debugImplementation(libs.test.compose.manifest)
}

/** Which version of a crate is in use. */
fun crate(name: String): String {
    val lock = providers.fileContents(layout.projectDirectory.file("../../../Cargo.lock")).asText.get()
    return checkNotNull(Regex("name = \"$name\"\\s+version = \"([^\"]+)\"").find(lock)) {
        "$name is not in Cargo.lock"
    }.groupValues[1]
}

configurations.configureEach {
    resolutionStrategy.eachDependency {
        if (requested.group == "org.rustls") useVersion(crate("rustls-platform-verifier-android"))
    }
}

@UntrackedTask(because = "Cargo knows best what has changed")
abstract class BuildCore @Inject constructor(private val processes: ExecOperations) : DefaultTask() {
    @get:Internal abstract val script: RegularFileProperty
    @get:Input abstract val architectures: ListProperty<String>
    @get:Input abstract val profile: Property<String>
    @get:Input abstract val ndk: Property<String>
    @get:Input abstract val minimum: Property<Int>
    @get:OutputDirectory abstract val libraries: DirectoryProperty
    @get:OutputDirectory abstract val declarations: DirectoryProperty

    @TaskAction
    fun build() {
        architectures.get().forEachIndexed { index, architecture ->
            processes.exec {
                commandLine(
                    script.get().asFile.path, architecture, profile.get(), ndk.get(), minimum.get(),
                    libraries.get().asFile.path,
                )
                // They are the same for all.
                if (index == 0) args(declarations.get().asFile.path)
            }
        }
    }
}

androidComponents {
    onVariants { variant ->
        val isRelease = variant.buildType == "release"
        // Android Studio says what the device that it is about to run on takes.
        val injected = providers.gradleProperty("android.injected.build.abi").orNull
        val wanted = injected?.split(",")?.firstOrNull { it == "arm64-v8a" || it == "x86_64" }
        val task = tasks.register<BuildCore>("buildCore${variant.name.replaceFirstChar(Char::uppercase)}") {
            script = rootDir.resolve("Scripts/build-core.sh")
            architectures = when {
                isRelease -> listOf("arm64-v8a", "x86_64")
                else -> listOf(wanted ?: "arm64-v8a")
            }
            profile = if (isRelease) "release" else "debug"
            ndk = androidComponents.sdkComponents.ndkDirectory.map { it.asFile.path }
            minimum = android.defaultConfig.minSdk!!
        }
        variant.sources.jniLibs?.addGeneratedSourceDirectory(task, BuildCore::libraries)
        variant.sources.kotlin?.addGeneratedSourceDirectory(task, BuildCore::declarations)
    }
}
