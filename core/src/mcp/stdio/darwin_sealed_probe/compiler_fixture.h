/* Test-only stable CIndex ABI subset. See llvm/clang/include/clang-c/{Index,CXString}.h.
 * No dependency on libclang (including its constructors) before sandboxing. */
#include <dlfcn.h>
#include <stddef.h>
#include <string.h>

struct CXUnsavedFile { const char *name, *contents; unsigned long length; };
struct CXString { const void *data; unsigned flags; };
typedef struct CXTranslationUnitImpl *unit_t;
/* Values and integer types follow exactly the positive C enum domain from
 * clang-c/CXErrorCode.h and clang-c/CXDiagnostic.h on supported Apple ABI. */
enum CXErrorCode { CXError_Success, CXError_Failure, CXError_Crashed,
                   CXError_InvalidArguments, CXError_ASTReadError };
enum CXDiagnosticSeverity { CXDiagnostic_Ignored, CXDiagnostic_Note,
    CXDiagnostic_Warning, CXDiagnostic_Error, CXDiagnostic_Fatal };
typedef struct {
    void *(*index)(int, int);
    void (*drop_index)(void *);
    enum CXErrorCode (*parse)(void *, const char *, const char *const *, int, struct CXUnsavedFile *,
                 unsigned, unsigned, unit_t *);
    void (*drop_unit)(unit_t);
    unsigned (*count)(unit_t);
    void *(*diagnostic)(unit_t, unsigned);
    enum CXDiagnosticSeverity (*severity)(void *);
    struct CXString (*spelling)(void *);
    const char *(*text)(struct CXString);
    void (*drop_string)(struct CXString);
    void (*drop_diagnostic)(void *);
    void (*crash_recovery)(unsigned);
} compiler_api;

static int load_compiler(compiler_api *api) {
    /* The only allowed image is an installed, canonical, already admitted DSO.
     * No fallback name/search path, global symbols, injected library or executable. */
    void *image = dlopen(OMS_DSO, RTLD_LOCAL | RTLD_NOW);
    if (!image) return 0;
#define LOAD(field, name) do { \
    void *p = dlsym(image, name); \
    if (!p) return 0; \
    _Static_assert(sizeof(api->field) == sizeof(p), "function pointer ABI"); \
    memcpy(&api->field, &p, sizeof(p)); \
} while (0)
    LOAD(index,"clang_createIndex"); LOAD(drop_index,"clang_disposeIndex");
    LOAD(parse,"clang_parseTranslationUnit2"); LOAD(drop_unit,"clang_disposeTranslationUnit");
    LOAD(count,"clang_getNumDiagnostics"); LOAD(diagnostic,"clang_getDiagnostic");
    LOAD(severity,"clang_getDiagnosticSeverity"); LOAD(spelling,"clang_getDiagnosticSpelling");
    LOAD(text,"clang_getCString"); LOAD(drop_string,"clang_disposeString");
    LOAD(drop_diagnostic,"clang_disposeDiagnostic"); LOAD(crash_recovery,"clang_toggleCrashRecovery");
#undef LOAD
    api->crash_recovery(0);
    return 1;
}

/* This is a native compiler feasibility check, NOT the clangd binary or an LSP server. */
static char parse_slot(compiler_api *api, char lane, const char *bytes, size_t size) {
    const int cpp = lane == 'P';
    const char *args[] = {
        "-x", cpp ? "c++" : "c", cpp ? "-std=c++17" : "-std=c17",
        "-fsyntax-only", "-fno-modules", "-nostdinc", "-isysroot", OMS_SDK,
        "-isystem", OMS_RESOURCE_INCLUDE, "-isystem", OMS_SDK_INCLUDE
    };
    struct CXUnsavedFile source = { OMS_SLOT, bytes, (unsigned long)size };
    void *index = api->index(1, 0);
    if (!index) return 'E';
    unit_t tu = NULL;
    unsigned errors = 0, matched = 0;
    const char *marker = cpp ? "oms_probe_cpp_unresolved" : "oms_probe_c_unresolved";
    char result = 'E';
    if (api->parse(index, OMS_SLOT, args, (int)(sizeof(args)/sizeof(args[0])),
                   &source, 1, 0, &tu) == CXError_Success && tu) {
        unsigned n = api->count(tu);
        if (n <= 32) {
            for (unsigned i = 0; i < n; ++i) {
                void *d = api->diagnostic(tu, i);
                if (!d) { errors += 32; break; }
                if (api->severity(d) >= CXDiagnostic_Error) {
                    ++errors;
                    struct CXString spelling = api->spelling(d);
                    const char *text = api->text(spelling);
                    if (text && strstr(text, marker)) ++matched;
                    api->drop_string(spelling);
                }
                api->drop_diagnostic(d);
            }
            result = errors == 0 ? '0' : errors == 1 && matched == 1 ? '1' : 'E';
        }
    }
    if (tu) api->drop_unit(tu);
    api->drop_index(index);
    return result;
}
