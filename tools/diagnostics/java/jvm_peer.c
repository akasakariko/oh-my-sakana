/* SPDX-License-Identifier: MIT
 * A dedicated forkless launcher. No java command, shell, arbitrary class, user arguments, PATH or project.
 * Headers are build-time OpenJDK JNI API. DSO, properties, compiler class and classpath are literals. */
#include <dlfcn.h>
#include <jni.h>
#include <stdlib.h>

#ifndef OMS_PACK
#ifdef OMS_KOTLIN
#define OMS_PACK "/opt/oms/diagnostics/kotlin/1"
#else
#define OMS_PACK "/opt/oms/diagnostics/java/1"
#endif
#endif
#ifdef __APPLE__
#define OMS_JVM "/jdk/lib/server/libjvm.dylib"
#else
#define OMS_JVM "/jdk/lib/server/libjvm.so"
#endif
#ifdef OMS_KOTLIN
#define OMS_MAIN "oms/diagnostics/KotlinDiagnostics"
#define OMS_CLASSPATH OMS_PACK "/peer.jar:" OMS_PACK "/gson.jar:" OMS_PACK "/kotlin-compiler.jar:" OMS_PACK "/kotlin-stdlib.jar:" OMS_PACK "/kotlinx-coroutines-core-jvm.jar:" OMS_PACK "/annotations-13.0.jar"
#else
#define OMS_MAIN "oms/diagnostics/JavaDiagnostics"
#define OMS_CLASSPATH OMS_PACK "/peer.jar:" OMS_PACK "/gson.jar"
#endif

int main(int argc, char **argv) {
    (void)argv;
    if (argc != 1) return 2;
    void *lib = dlopen(OMS_PACK OMS_JVM, RTLD_NOW | RTLD_GLOBAL);
    if (!lib) return 3;
    typedef jint (JNICALL *Create)(JavaVM **, void **, void *);
    Create create = (Create)dlsym(lib, "JNI_CreateJavaVM");
    if (!create) return 3;
    JavaVMOption options[] = {
#ifdef __APPLE__
        /* Do not opt into JIT entitlements for diagnostics. HotSpot still initializes its trusted
         * interpreter; the normal native macOS gate must prove this works under the unmodified sandbox. */
        {"-Xint", NULL},
#endif
        {"-Djava.home=" OMS_PACK "/jdk", NULL}, {"-Djava.class.path=" OMS_CLASSPATH, NULL},
        {"-Djava.awt.headless=true", NULL}, {"-Djava.io.tmpdir=/__oms_c_lsp_buffers", NULL},
        {"-Duser.home=/__oms_c_lsp_buffers", NULL}, {"-Dfile.encoding=UTF-8", NULL},
        {"-Duser.language=en", NULL}, {"-Duser.country=US", NULL},
        {"-XX:+DisableAttachMechanism", NULL}, {"-XX:-UsePerfData", NULL},
        {"-XX:-UseContainerSupport", NULL}, {"-XX:ActiveProcessorCount=2", NULL},
        {"-XX:+UseSerialGC", NULL}, {"-Xshare:off", NULL}, {"-Xmx384m", NULL},
#ifdef OMS_KOTLIN
        {"-Doms.kotlin.stdlib=" OMS_PACK "/kotlin-stdlib.jar", NULL},
#endif
    };
    JavaVMInitArgs args = { JNI_VERSION_1_8, (jint)(sizeof(options)/sizeof(options[0])), options, JNI_FALSE };
    JavaVM *vm = NULL; JNIEnv *env = NULL;
    if (create(&vm, (void **)&env, &args) != JNI_OK) return 4;
    jclass cls = (*env)->FindClass(env, OMS_MAIN);
    if (!cls) return 5;
    jmethodID main_method = (*env)->GetStaticMethodID(env, cls, "main", "([Ljava/lang/String;)V");
    jclass string_class = (*env)->FindClass(env, "java/lang/String");
    if (!main_method || !string_class) return 5;
    jobjectArray empty = (*env)->NewObjectArray(env, 0, string_class, NULL);
    if (!empty) return 5;
    (*env)->CallStaticVoidMethod(env, cls, main_method, empty);
    if ((*env)->ExceptionCheck(env)) return 6;
    return (*vm)->DestroyJavaVM(vm) == JNI_OK ? 0 : 7;
}
