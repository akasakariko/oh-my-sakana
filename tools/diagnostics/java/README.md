# OMS Javac diagnostics pack (ABI 1)

Per edited ordinary Java 21 source file: in-memory JDK parser and attribution, named Java platform
references only. No source/classpath from the current directory, project modules, annotation
processors, plug-ins, class emission, or program execution. `module-info.java` needs a project
and returns unavailable. The native JNI bootstrap does not execute a shell or a JDK command.

An administrator can build the pack on a separate machine (C compiler + verified OpenJDK
Temurin 21.0.13.1+2 archive, Python 3.11+, official Gson 2.13.2 JAR). Obtain trusted artifacts independently.
The offline staging script verifies the Gson checksum, creates only a **new** directory, and
copies each required regular runtime file individually. Nothing is installed or downloaded.

    python3 package.py java /tmp/oms-java-stage --jdk-archive /path/to/official-Temurin-21.0.13.1+2.tar.gz --gson /path/to/gson-2.13.2.jar

The final immutable pack layout is `/opt/oms/diagnostics/java/1/`, with program `oms-javac`.
An administrator must deploy regular independent files owned by root under protected ancestors.
Do not point OMS at user-writable build outputs, the active Java installation or a project. After
provisioning, the actual OMS integration gate is `tools/diagnostics/oms_jvm_swift_cases.py /path/to/oms java`.

The disposable native preparation command on Linux x86_64 or macOS arm64 is

    python3 tools/diagnostics/prepare_jvm_dotnet_swift_ci.py --stage /tmp/new-stage java

The builder does not install to the host. Native OMS edit verification is separate and required.

The fixed Temurin archive is checked before extracting its runtime, not selected by a Java version string or JAVA_HOME. Binding/visibility/import ambiguities can hide an unchanged type error, so those diagnostics are displayed without definitive new/cleared counts.
