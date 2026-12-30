# OMS Kotlin K2 diagnostics pack (ABI 1)

One ordinary Kotlin/JVM 2.2.21 `.kt` source in memory, using JetBrains' real light-tree/FIR
frontend with the pinned Kotlin standard library and JDK. No PSI workspace discovery, Gradle,
Maven, daemon, KAPT, compiler plug-ins, scripts, code generation or application execution. This
does not check other source files, libraries or targets in the project. `.kts` is not eligible.

Use the offline [JVM pack builder](../java/README.md) with the separately verified official
JetBrains `kotlin-compiler-2.2.21.zip`; the staging script also verifies its exact checksum.
Only the four named jars are shipped; the separate reflection JAR used for **pack building**
is not part of the runtime. From this trusted source checkout:

    python3 ../java/package.py kotlin /tmp/oms-kotlin-stage --jdk-archive /path/to/official-Temurin-21.0.13.1+2.tar.gz --gson /path/to/gson-2.13.2.jar --kotlin-zip /path/to/kotlin-compiler-2.2.21.zip

The protected installation root is `/opt/oms/diagnostics/kotlin/1/`, with executable `oms-k2`;
no system/user Kotlin installation is run. Run the real OMS CLI integration gate for `kotlin`
after provisioning.

The disposable native preparation command on Linux x86_64 or macOS arm64 is

    python3 tools/diagnostics/prepare_jvm_dotnet_swift_ci.py --stage /tmp/new-stage kotlin

The builder does not install to the host. Native OMS edit verification is separate and required.

The fixed Temurin archive is checked before extracting its runtime, not selected by a Java version string or JAVA_HOME. Binding/visibility/import ambiguities can hide an unchanged type error, so those diagnostics are displayed without definitive new/cleared counts.
