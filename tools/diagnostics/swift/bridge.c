/* SPDX-License-Identifier: MIT
 * Synchronous public SourceKit C API; no file lookup, subprocesses, build system or macros are registered.
 * Explicit in-process library, standard-library resource path and arguments from a pinned compiler bundle.
 */
#include "bridge.h"
#include <sourcekitd/sourcekitd.h>
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PACK "/opt/oms/diagnostics/swift/1"
#define VIRTUAL "/__oms_c_lsp_buffers/"
#if defined(OMS_PROVISION_SWIFT_SHIMS) && defined(OMS_PROVISION_LIBRARY)
// The provisioner knows only its own temporary signed vendor member. Never compiled into the installed peer.
#define LIB OMS_PROVISION_LIBRARY
#elif defined(__APPLE__)
// The similarly named sourcekitd.framework is the XPC client. Never open it or authorize a Mach service.
#define LIB PACK "/usr/lib/sourcekitdInProc.framework/Versions/A/sourcekitdInProc"
#else
#define LIB PACK "/usr/lib/libsourcekitdInProc.so"
#endif

#define APIS(X) X(initialize) X(shutdown) X(uid_get_from_cstr) X(request_dictionary_create) \
 X(request_dictionary_set_uid) X(request_dictionary_set_string) X(request_dictionary_set_stringbuf) \
 X(request_dictionary_set_int64) X(request_dictionary_set_value) X(request_array_create) \
 X(request_array_set_string) X(request_release) X(send_request_sync) X(response_is_error) X(response_dispose) \
 X(response_get_value) X(variant_get_type) X(variant_dictionary_get_value) X(variant_array_get_count) \
 X(variant_array_get_value) X(variant_int64_get_value) X(variant_string_get_ptr) X(variant_string_get_length) \
 X(variant_uid_get_value)
#define DECLARE(name) static __typeof__(&sourcekitd_ ## name) sk_ ## name;
APIS(DECLARE)
#undef DECLARE

int oms_sk_start(void) {
    void *handle=dlopen(LIB,RTLD_NOW|RTLD_LOCAL);
    if (!handle) return 0;
#define RESOLVE(name) sk_ ## name=dlsym(handle,"sourcekitd_" #name); if(!sk_ ## name) return 0;
    APIS(RESOLVE)
#undef RESOLVE
    sk_initialize(); return 1;
}
void oms_sk_stop(void) { sk_shutdown(); }
struct oms_sk_report {
    sourcekitd_response_t response;
    sourcekitd_variant_t array;
    char file[112];
    int partial;
};
static sourcekitd_object_t request(const char *kind) {
    sourcekitd_object_t o=sk_request_dictionary_create(NULL,NULL,0);
    sk_request_dictionary_set_uid(o,sk_uid_get_from_cstr("key.request"),sk_uid_get_from_cstr(kind)); return o;
}
static int ok(sourcekitd_response_t r) {return r && !sk_response_is_error(r);}
static sourcekitd_response_t send(sourcekitd_object_t req) {
    sourcekitd_response_t r=sk_send_request_sync(req); sk_request_release(req);return r;
}
static int close_document(const char *file) {
    sourcekitd_object_t req=request("source.request.editor.close");
    sk_request_dictionary_set_string(req,sk_uid_get_from_cstr("key.name"),file);
    sourcekitd_response_t r=send(req); int good=ok(r); if(r) sk_response_dispose(r); return good;
}
static void arguments(sourcekitd_object_t req,const char *file) {
    const char *args[] = {file,"-module-name","OMSStandalone",
#ifdef OMS_PROVISION_SWIFT_SHIMS
#if defined(OMS_PROVISION_OVERLAY) && defined(OMS_PROVISION_CACHE)
        "-vfsoverlay",OMS_PROVISION_OVERLAY,"-Xcc","-ivfsoverlay","-Xcc",OMS_PROVISION_OVERLAY,
        "-module-cache-path",OMS_PROVISION_CACHE,
#else
        "-module-cache-path",PACK "/build-cache",
#endif
#else
        "-module-cache-path",VIRTUAL,"-Xcc","-fmodule-file=SwiftShims=" PACK "/SwiftShims.pcm",
        "-Xcc","-fno-implicit-modules",
#endif
        "-resource-dir",PACK "/usr/lib/swift",
#ifdef __APPLE__
        // The arm64 pure Swift standard library is shipped by swift.org. No Darwin SDK/framework is used
        // by this checker. The existing resource root has no SDK contents and no host fallback is admitted.
        "-target","arm64-apple-macosx14.0","-sdk",PACK "/usr/lib/swift",
#else
        "-sdk",VIRTUAL,
#endif
        "-Xfrontend","-disable-implicit-concurrency-module-import","-Xfrontend","-disable-implicit-string-processing-module-import",
        "-Xfrontend","-disable-objc-interop"};
    sourcekitd_object_t arr=sk_request_array_create(NULL,0);
    for(size_t i=0;i<sizeof(args)/sizeof(args[0]);i++)
        sk_request_array_set_string(arr,SOURCEKITD_ARRAY_APPEND,args[i]);
    sk_request_dictionary_set_value(req,sk_uid_get_from_cstr("key.compilerargs"),arr);
    sk_request_release(arr);
}
static sourcekitd_variant_t field(sourcekitd_variant_t v,const char *name) {
    return sk_variant_dictionary_get_value(v,sk_uid_get_from_cstr(name));
}
oms_sk_report *oms_sk_analyze(const char *text,size_t size,uint64_t revision) {
    if(size>262144) return NULL;
    oms_sk_report *result=calloc(1,sizeof(*result)); if(!result) return NULL;
    if(snprintf(result->file,sizeof(result->file),VIRTUAL "oms_%llu.swift",(unsigned long long)revision)<1) {
        free(result); return NULL;
    }
    sourcekitd_object_t open=request("source.request.editor.open");
    sk_request_dictionary_set_string(open,sk_uid_get_from_cstr("key.name"),result->file);
    sk_request_dictionary_set_stringbuf(open,sk_uid_get_from_cstr("key.sourcetext"),text,size);
    sk_request_dictionary_set_int64(open,sk_uid_get_from_cstr("key.syntactic_only"),1);
    sk_request_dictionary_set_int64(open,sk_uid_get_from_cstr("key.enablediagnostics"),1);
    sk_request_dictionary_set_int64(open,sk_uid_get_from_cstr("key.enablesyntaxmap"),0);
    sk_request_dictionary_set_int64(open,sk_uid_get_from_cstr("key.enablesubstructure"),0);
    arguments(open,result->file);sourcekitd_response_t r=send(open);
    if(!ok(r)) {if(r) sk_response_dispose(r);free(result);return NULL;}
    // This synchronous editor.open requests parse-only diagnostics for these exact bytes. A parse error
    // may suppress independent semantic findings despite a successful subsequent semantic request.
    sourcekitd_variant_t parsed=sk_response_get_value(r);
    if(sk_variant_get_type(parsed)!=SOURCEKITD_VARIANT_TYPE_DICTIONARY){sk_response_dispose(r);(void)close_document(result->file);free(result);return NULL;}
    sourcekitd_variant_t stage=field(parsed,"key.diagnostic_stage"), syntax=field(parsed,"key.diagnostics");
    if(sk_variant_get_type(stage)!=SOURCEKITD_VARIANT_TYPE_UID ||
       sk_variant_uid_get_value(stage)!=sk_uid_get_from_cstr("source.diagnostic.stage.swift.parse") ||
       (sk_variant_get_type(syntax)!=SOURCEKITD_VARIANT_TYPE_ARRAY && sk_variant_get_type(syntax)!=SOURCEKITD_VARIANT_TYPE_NULL) ||
       (sk_variant_get_type(syntax)==SOURCEKITD_VARIANT_TYPE_ARRAY && sk_variant_array_get_count(syntax)>256)) {
        sk_response_dispose(r);(void)close_document(result->file);free(result);return NULL;
    }
    size_t syntax_count=sk_variant_get_type(syntax)==SOURCEKITD_VARIANT_TYPE_ARRAY ? sk_variant_array_get_count(syntax) : 0;
    for(size_t i=0;i<syntax_count;i++) {
        sourcekitd_variant_t entry=sk_variant_array_get_value(syntax,i);
        sourcekitd_variant_t severity=field(entry,"key.severity");
        if(sk_variant_get_type(severity)!=SOURCEKITD_VARIANT_TYPE_UID){sk_response_dispose(r);(void)close_document(result->file);free(result);return NULL;}
        if(sk_variant_uid_get_value(severity)==sk_uid_get_from_cstr("source.diagnostic.severity.error")) result->partial=1;
    }
    sk_response_dispose(r);
    sourcekitd_object_t pull=request("source.request.diagnostics");
    sk_request_dictionary_set_string(pull,sk_uid_get_from_cstr("key.sourcefile"),result->file);
    arguments(pull,result->file);r=send(pull);
    int good=close_document(result->file);
    if(!ok(r)||!good) {if(r) sk_response_dispose(r);free(result);return NULL;}
    result->response=r; sourcekitd_variant_t whole=sk_response_get_value(r);
    if(sk_variant_get_type(whole)!=SOURCEKITD_VARIANT_TYPE_DICTIONARY) {oms_sk_free(result);return NULL;}
    result->array=field(whole,"key.diagnostics");
    if(sk_variant_get_type(result->array)!=SOURCEKITD_VARIANT_TYPE_ARRAY || sk_variant_array_get_count(result->array)>256) {
        oms_sk_free(result);return NULL;
    }
    // In particular, SourceKit returns only sema_no_import for a missing project module even if
    // an independent type mismatch is still in the same buffer. Keep the real error, not a false clear.
    for(size_t i=0;i<sk_variant_array_get_count(result->array);i++) {
        sourcekitd_variant_t d=sk_variant_array_get_value(result->array,i);
        if(sk_variant_get_type(d)!=SOURCEKITD_VARIANT_TYPE_DICTIONARY) {oms_sk_free(result);return NULL;}
        sourcekitd_variant_t id=field(d,"key.id");
        if(sk_variant_get_type(id)!=SOURCEKITD_VARIANT_TYPE_STRING) {oms_sk_free(result);return NULL;}
        const char *code=sk_variant_string_get_ptr(id);
        if(!code || !*code) {oms_sk_free(result);return NULL;}
        sourcekitd_variant_t sv=field(d,"key.severity");
        if(sk_variant_get_type(sv)!=SOURCEKITD_VARIANT_TYPE_UID){oms_sk_free(result);return NULL;}
        // Missing imported declarations, ambiguous names and unusable receiver types suppress later
        // analysis. Only positively recognized local conversion errors represent a complete phase.
        if(sk_variant_uid_get_value(sv)==sk_uid_get_from_cstr("source.diagnostic.severity.error") &&
           strcmp(code,"cannot_convert_initializer_value") && strcmp(code,"cannot_convert_return_expr") &&
           strcmp(code,"cannot_convert_argument_value")) result->partial=1;
    }
    return result;
}
int oms_sk_partial(const oms_sk_report *r) { return r->partial; }
long oms_sk_count(const oms_sk_report *r) {return (long)sk_variant_array_get_count(r->array);}
int oms_sk_entry(const oms_sk_report *r,size_t at,struct oms_sk_finding *out) {
    if(at>=sk_variant_array_get_count(r->array)) return 0;
    sourcekitd_variant_t d=sk_variant_array_get_value(r->array,at);
    if(sk_variant_get_type(d)!=SOURCEKITD_VARIANT_TYPE_DICTIONARY) return 0;
    sourcekitd_variant_t sev=field(d,"key.severity"), desc=field(d,"key.description"), file=field(d,"key.filepath");
    sourcekitd_variant_t line=field(d,"key.line"), col=field(d,"key.column");
    if(sk_variant_get_type(sev)!=SOURCEKITD_VARIANT_TYPE_UID || sk_variant_get_type(desc)!=SOURCEKITD_VARIANT_TYPE_STRING ||
        sk_variant_get_type(file)!=SOURCEKITD_VARIANT_TYPE_STRING || strcmp(sk_variant_string_get_ptr(file),r->file) ||
        sk_variant_get_type(line)!=SOURCEKITD_VARIANT_TYPE_INT64 || sk_variant_get_type(col)!=SOURCEKITD_VARIANT_TYPE_INT64) return 0;
    sourcekitd_uid_t s=sk_variant_uid_get_value(sev);
    if(s==sk_uid_get_from_cstr("source.diagnostic.severity.error")) out->severity=1;
    else if(s==sk_uid_get_from_cstr("source.diagnostic.severity.warning")) out->severity=2;
    else if(s==sk_uid_get_from_cstr("source.diagnostic.severity.note")) out->severity=3;
    else return 0;
    out->line=sk_variant_int64_get_value(line);out->column=sk_variant_int64_get_value(col);
    out->start=-1;out->length=0;
    sourcekitd_variant_t spans=field(d,"key.ranges");
    if(sk_variant_get_type(spans)==SOURCEKITD_VARIANT_TYPE_ARRAY && sk_variant_array_get_count(spans)>0) {
        sourcekitd_variant_t first=sk_variant_array_get_value(spans,0);
        if(sk_variant_get_type(first)!=SOURCEKITD_VARIANT_TYPE_DICTIONARY) return 0;
        sourcekitd_variant_t off=field(first,"key.offset"),len=field(first,"key.length");
        if(sk_variant_get_type(off)!=SOURCEKITD_VARIANT_TYPE_INT64 || sk_variant_get_type(len)!=SOURCEKITD_VARIANT_TYPE_INT64) return 0;
        out->start=sk_variant_int64_get_value(off);out->length=sk_variant_int64_get_value(len);
        if(out->start<0 || out->length<0) return 0;
    }
    out->message=sk_variant_string_get_ptr(desc);out->size=sk_variant_string_get_length(desc);
    return out->message && out->size>0 && out->size<=4096;
}
void oms_sk_free(oms_sk_report *r) {if(r){if(r->response)sk_response_dispose(r->response);free(r);}}
