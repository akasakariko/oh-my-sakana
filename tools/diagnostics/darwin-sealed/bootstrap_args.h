/* Parse only the fixed arguments manufactured by the trusted OMS host.
 * Portable for direct contract tests. No environment, filesystem or dylib
 * access; this derives strings only. Not an alternate launcher. */
#ifndef OMS_DARWIN_SEALED_ARGUMENTS_H
#define OMS_DARWIN_SEALED_ARGUMENTS_H
#include "bootstrap.h"
#include <string.h>

#define OMS_ASSET_PATH_CAP 4097
static int trusted_argument_path(const char *p) {
    /* Paths are independently checked for trust by the parent; reject
     * ambiguous spellings and control characters even if invoked manually. */
    if(!p || p[0]!='/' || !p[1] || strlen(p)>OMS_ASSET_PATH_CAP-1 ||
       p[strlen(p)-1]=='/' || strstr(p,"//"))return 0;
    for(const unsigned char *c=(const unsigned char *)p;*c;c++)
        if(!((*c>='A'&&*c<='Z')||(*c>='a'&&*c<='z')||(*c>='0'&&*c<='9')||
             *c=='/'||*c=='.'||*c=='_'||*c=='-'))return 0;
    const char *at=p+1;
    while(*at) {
        const char *end=strchr(at,'/');size_t n=end?(size_t)(end-at):strlen(at);
        if(n==0||(n==1&&at[0]=='.')||(n==2&&at[0]=='.'&&at[1]=='.'))return 0;
        if(!end)break;
        at=end+1;
    }
    return 1;
}
static int apple_clang_image(const char *p) {
    if(!trusted_argument_path(p))return 0;
    if(!strcmp(p,"/Library/Developer/CommandLineTools/usr/lib/libclang.dylib"))return 1;
    static const char prefix[]="/Applications/Xcode";
    static const char suffix[]=".app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/libclang.dylib";
    size_t n=strlen(p), a=sizeof(prefix)-1,b=sizeof(suffix)-1;
    if(n<a+b||strncmp(p,prefix,a)||strcmp(p+n-b,suffix))return 0;
    for(size_t i=a;i<n-b;i++) if(p[i]=='/')return 0;
    return 1;
}

/* Do not admit '+' as a general path character. The two selected Apple
 * libc++ layouts contain it in this literal suffix; the host passes a
 * closed location tag instead of introducing a new caller-supplied path. */
static int append_fixed(char dst[OMS_ASSET_PATH_CAP],const char*base,size_t n,const char*suffix){
    size_t tail=strlen(suffix);
    if(n>=OMS_ASSET_PATH_CAP || tail>=OMS_ASSET_PATH_CAP-n)return 0;
    memcpy(dst,base,n);
    memcpy(dst+n,suffix,tail+1);
    return 1;
}
static int oms_clang_arguments(int argc,char *const argv[],struct oms_clang_assets *out,
                               char libcxx[OMS_ASSET_PATH_CAP]){
    if(argc<7)return 0;
    int cpp=!strcmp(argv[1],"cpp");
    if((!cpp&&strcmp(argv[1],"c")) || argc!=(cpp?8:7) || !apple_clang_image(argv[3]))return 0;
    for(int i=4;i<=6;i++)if(!trusted_argument_path(argv[i]))return 0;
    char sdk_include[OMS_ASSET_PATH_CAP];
    if(!append_fixed(sdk_include,argv[4],strlen(argv[4]),"/usr/include") ||
       strcmp(sdk_include,argv[6]))return 0;
    *out=(struct oms_clang_assets){.cpp=cpp,.dso=argv[3],.sdk=argv[4],
        .resource_include=argv[5],.sdk_include=argv[6]};
    if(!cpp)return 1;
    if(!strcmp(argv[7],"sdk-libcxx")){
        if(!append_fixed(libcxx,out->sdk_include,strlen(out->sdk_include),"/c++/v1"))return 0;
    }else if(!strcmp(argv[7],"toolchain-libcxx")){
        /* apple_clang_image proved this suffix on the independently
         * selected and checked CLT/Xcode image. */
        static const char suffix[]="/lib/libclang.dylib";
        size_t n=strlen(out->dso)-(sizeof(suffix)-1);
        if(!append_fixed(libcxx,out->dso,n,"/include/c++/v1"))return 0;
    }else return 0;
    out->cpp_include[0]=libcxx;out->cpp_count=1;
    return 1;
}
#endif
