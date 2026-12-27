# Android binding build evidence

Linux x86_64, Java 21. Local preview only. Compiled generated Kotlin unchanged. JNA 5.6.0 lacks internal.Cleaner. Use the [official 5.17.0 AAR](https://repo.maven.apache.org/maven2/net/java/dev/jna/jna/5.17.0/jna-5.17.0.aar) with its native libraries in Android packaging. [POM](https://repo.maven.apache.org/maven2/net/java/dev/jna/jna/5.17.0/jna-5.17.0.pom) offers Apache-2.0 or LGPL-2.1+. Use Apache-2.0 and preserve license and notices on redistribution. No binaries included.

Verified Maven SHA-1 sidecars and recorded SHA-256 pins below. Use only the AAR for Android. The desktop jar is listed for provenance.

```
4dbeffffa665d97ad5aa7eee297531d3c841a86716ab7f774fd6956422b3cf38  jna-5.17.0.aar
d139557765f1668044aaf88ca258b319cacf73748b58fdb7b95a7fc4011d4129  classes.jar
b3a9408e7c51e08ef0e3bfcc08f443f6ec0f6191ba8cd7c18d53d2b22e5bdbc0  jna-5.17.0.jar
d7c4949bb77b007bed188c9b15b8267a3222dc9b9c517f05d1899f9e885fb79e  rust-std-1.98.1-aarch64-linux-android.tar.xz
```

[Rust std](https://static.rust-lang.org/dist/rust-std-1.98.1-aarch64-linux-android.tar.xz) verified against official .sha256 and installed under an isolated SYSROOT matching rustc 1.98.1. Set NDK to r27d, KLIB to Gradle 8.9 lib, SDK to Android SDK, ANNOTATIONS to annotation-jvm 1.8.1 and COROUTINES to kotlinx-coroutines-core-jvm 1.7.3. Run from this directory with a populated Cargo cache.

```sh
set -eu
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android26-clang"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="--sysroot=$SYSROOT"
cargo build --manifest-path ffi/Cargo.toml --locked --offline --target aarch64-linux-android
file ffi/target/aarch64-linux-android/debug/libharw_app_adapter_ffi.so
unzip -p "$AAR" classes.jar > classes.jar
java -cp "$KLIB/*" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect \
  -classpath "$SDK/platforms/android-35/android.jar:$KLIB/kotlin-stdlib-1.9.23.jar:$ANNOTATIONS:classes.jar:$COROUTINES" \
  -d sdk-kotlin.jar ffi/generated/uniffi/harw_app_adapter/*.kt
unzip -Z1 sdk-kotlin.jar | grep LocalPreview.class
```

Observed AArch64 ELF and LocalPreview JVM class. No APK packaging, device loading, runtime ABI round trip, Binder, pairing or inference tested.
