/* Genuine compiler-backed standalone C/C++ diagnostics. The Apple compiler
 * image is mapped only by the already-sealed fixed bootstrap. No project
 * commands, compilation database, plugins, modules, or real workspace VFS. */
#ifdef __APPLE__
#define _DARWIN_C_SOURCE 1
#endif
#include "bootstrap.h"
#include "json.h"
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define ROOT "/__oms_c_lsp_buffers/"
#define MAX_PATH 1024
#define DOCS 20
#define ALIASES 128
#define DOC_BYTES (256u*1024u)
#define ALL_BYTES (2u*1024u*1024u)
#define MAX_DIAGS 128
struct CXUnsavedFile { const char *name,*contents;unsigned long length; };
struct CXString { const void *data;unsigned flags; };
struct CXSourceLocation { const void *ptr[2]; unsigned data; };
struct CXSourceRange { const void *ptr[2]; unsigned begin,end; };
struct CXToken { unsigned data[4]; void *ptr; };
typedef struct CXTranslationUnitImpl *unit_t;
enum CXErrorCode { CXError_Success,CXError_Failure,CXError_Crashed,CXError_InvalidArguments,CXError_ASTReadError };
enum CXDiagnosticSeverity { CXDiagnostic_Ignored,CXDiagnostic_Note,CXDiagnostic_Warning,CXDiagnostic_Error,CXDiagnostic_Fatal };
static struct {
 void*(*index)(int,int);
 void(*drop_index)(void*);
 enum CXErrorCode(*parse)(void*,const char*,const char*const*,int,struct CXUnsavedFile*,unsigned,unsigned,unit_t*);
 void(*drop_unit)(unit_t);
 unsigned(*count)(unit_t);
 void*(*diagnostic)(unit_t,unsigned);
 enum CXDiagnosticSeverity(*severity)(void*);
 struct CXString(*spelling)(void*);
 struct CXSourceLocation(*location)(void*);
 void(*expansion)(struct CXSourceLocation,void**,unsigned*,unsigned*,unsigned*);
 unsigned(*range_count)(void*);
 struct CXSourceRange(*range)(void*,unsigned);
 struct CXSourceLocation(*range_start)(struct CXSourceRange);
 struct CXSourceLocation(*range_end)(struct CXSourceRange);
 unsigned(*fix_count)(void*);
 struct CXString(*fix)(void*,unsigned,struct CXSourceRange*);
 struct CXToken*(*token)(unit_t,struct CXSourceLocation);
 struct CXSourceRange(*token_extent)(unit_t,struct CXToken);
 void(*drop_tokens)(unit_t,struct CXToken*,unsigned);
 struct CXString(*filename)(void*);
 const char*(*text)(struct CXString);
 void(*drop_string)(struct CXString);
 void(*drop_diagnostic)(void*);
 void(*crash_recovery)(unsigned);
} api;
static struct oms_clang_assets assets;

int oms_clang_prepare(const struct oms_clang_assets *configuration){
 assets=*configuration;
 int flags=RTLD_NOW|RTLD_LOCAL;
#ifdef __APPLE__
 flags|=RTLD_FIRST;
#endif
 void*image=dlopen(assets.dso,flags);
 if(!image)return 0;
#define LOAD(field,name) do {void*p=dlsym(image,name);if(!p)return 0;_Static_assert(sizeof(api.field)==sizeof(p),"CIndex ABI");memcpy(&api.field,&p,sizeof(p));}while(0)
 LOAD(index,"clang_createIndex");LOAD(drop_index,"clang_disposeIndex");
 LOAD(parse,"clang_parseTranslationUnit2");LOAD(drop_unit,"clang_disposeTranslationUnit");
 LOAD(count,"clang_getNumDiagnostics");LOAD(diagnostic,"clang_getDiagnostic");
 LOAD(severity,"clang_getDiagnosticSeverity");LOAD(spelling,"clang_getDiagnosticSpelling");
 LOAD(location,"clang_getDiagnosticLocation");LOAD(expansion,"clang_getExpansionLocation");
 LOAD(range_count,"clang_getDiagnosticNumRanges");LOAD(range,"clang_getDiagnosticRange");
 LOAD(range_start,"clang_getRangeStart");LOAD(range_end,"clang_getRangeEnd");
 LOAD(fix_count,"clang_getDiagnosticNumFixIts");LOAD(fix,"clang_getDiagnosticFixIt");
 LOAD(token,"clang_getToken");LOAD(token_extent,"clang_getTokenExtent");LOAD(drop_tokens,"clang_disposeTokens");
 LOAD(filename,"clang_getFileName");LOAD(text,"clang_getCString");
 LOAD(drop_string,"clang_disposeString");LOAD(drop_diagnostic,"clang_disposeDiagnostic");
 LOAD(crash_recovery,"clang_toggleCrashRecovery");
#undef LOAD
 api.crash_recovery(0);return 1;
}

struct doc {char *uri,*path,*text;int64_t version;};
static struct doc docs[DOCS];
static unsigned doc_count;
static size_t doc_bytes;
static int pathchar(unsigned char c){
 return (c>='a'&&c<='z')||(c>='A'&&c<='Z')||(c>='0'&&c<='9')||c=='.'||c=='_'||c=='-'||c=='+'||c=='/'||c==' '||c>=0x80;
}
/* Resolve only lexical names inside the nonexistent virtual root. Never use
 * realpath(), stat(), or a workspace path to resolve an editor document. */
static int normalize(const char*raw,char result[MAX_PATH]){
 size_t raw_size=strlen(raw);
 if(!json_utf8_valid(raw,raw_size)||strncmp(raw,ROOT,sizeof(ROOT)-1))return 0;
 /* Reject Unicode C1 controls and line/bidi formatting controls; virtual
  * source components may otherwise use valid UTF-8 (including CJK). */
 const unsigned char *u=(const unsigned char*)raw;
 for(size_t i=0;i+1<raw_size;i++){
  if(u[i]==0xc2&&u[i+1]>=0x80&&u[i+1]<=0x9f)return 0;
  if(i+2<raw_size&&u[i]==0xe2&&((u[i+1]==0x80&&
     (u[i+2]==0x8e||u[i+2]==0x8f||(u[i+2]>=0xa8&&u[i+2]<=0xae)))||
     (u[i+1]==0x81&&u[i+2]>=0xa6&&u[i+2]<=0xa9)))return 0;
 }
 size_t n=sizeof(ROOT)-1;memcpy(result,ROOT,n);
 size_t components[128];unsigned count=0;
 const char *p=raw+n;
 if(!*p)return 0;
 while(*p){
  const char *slash=strchr(p,'/');size_t len=slash?(size_t)(slash-p):strlen(p);
  if(!len||len>512)return 0;
  for(size_t i=0;i<len;i++)if(!pathchar((unsigned char)p[i]))return 0;
  if(len==1&&p[0]=='.'){}
  else if(len==2&&p[0]=='.'&&p[1]=='.'){if(!count)return 0;n=components[--count];}
  else{
   if(count==128||n+len+2>=MAX_PATH)return 0;
   components[count++]=n;
   if(n>sizeof(ROOT)-1)result[n++]='/';
   memcpy(result+n,p,len);n+=len;
  }
  if(!slash)break;
  p=slash+1;if(!*p)return 0;
 }
 if(!count)return 0;
 result[n]=0;return 1;
}
static int xdigit(unsigned char c){if(c>='0'&&c<='9')return c-'0';if(c>='a'&&c<='f')return c-'a'+10;if(c>='A'&&c<='F')return c-'A'+10;return -1;}
static char *uri_path(const char*uri){
 if(strncmp(uri,"file://",7))return NULL;
 char raw[MAX_PATH];size_t n=0;const char*p=uri+7;
 while(*p){
  unsigned char c=(unsigned char)*p++;
  if(c=='%'){if(!p[0]||!p[1])return NULL;int a=xdigit((unsigned char)p[0]),b=xdigit((unsigned char)p[1]);if(a<0||b<0)return NULL;c=(unsigned char)((a<<4)|b);p+=2;if(c=='/'||c=='\\')return NULL;}
  if(!pathchar(c)||n>=sizeof(raw)-1)return NULL;
  raw[n++]=(char)c;
 }
 raw[n]=0;char normalized[MAX_PATH];
 if(!normalize(raw,normalized)||strcmp(raw,normalized))return NULL;
 char *out=malloc(n+1);if(out)memcpy(out,raw,n+1);return out;
}
static int find_uri(const char*uri){for(unsigned i=0;i<doc_count;i++)if(!strcmp(docs[i].uri,uri))return (int)i;return -1;}
static int find_path(const char*path){for(unsigned i=0;i<doc_count;i++)if(!strcmp(docs[i].path,path))return (int)i;return -1;}
static void close_doc(unsigned i){
 doc_bytes-=strlen(docs[i].text);free(docs[i].uri);free(docs[i].path);free(docs[i].text);
 if(i+1<doc_count)docs[i]=docs[doc_count-1];
 memset(&docs[--doc_count],0,sizeof(docs[0]));
}
static int open_doc(const struct json*j,int td){
 char *uri=json_string(j,json_get(j,td,"uri"),MAX_PATH*3);
 char *text=json_string(j,json_get(j,td,"text"),DOC_BYTES);
 char *path=uri?uri_path(uri):NULL;
 int64_t version;
 if(!uri||!path||!text||!json_integer(j,json_get(j,td,"version"),&version)||version<=0||
    !json_equal(j,json_get(j,td,"languageId"),assets.cpp?"cpp":"c")||
    find_uri(uri)>=0||find_path(path)>=0||doc_count>=DOCS||strlen(text)>ALL_BYTES-doc_bytes){
  free(uri);free(path);free(text);return 0;
 }
 docs[doc_count++]=(struct doc){uri,path,text,version};doc_bytes+=strlen(text);return 1;
}
static int change_doc(const struct json*j,int td,int changes){
 char *uri=json_string(j,json_get(j,td,"uri"),MAX_PATH*3);
 int i=uri?find_uri(uri):-1;free(uri);
 int first=json_first(j,changes);int64_t version;
 if(i<0||first<0||j->t[first].next!=j->t[changes].next||
    json_get(j,first,"range")>=0||!json_integer(j,json_get(j,td,"version"),&version)||version<=docs[i].version)return 0;
 char *text=json_string(j,json_get(j,first,"text"),DOC_BYTES);
 if(!text||strlen(text)>ALL_BYTES-(doc_bytes-strlen(docs[i].text))){free(text);return 0;}
 doc_bytes-=strlen(docs[i].text);free(docs[i].text);docs[i].text=text;docs[i].version=version;doc_bytes+=strlen(text);return 1;
}
struct overlay {char name[MAX_PATH];unsigned doc;};
static int append_alias(struct overlay *o,unsigned *count,const char*name,unsigned doc){
 for(unsigned i=0;i<*count;i++)if(!strcmp(o[i].name,name))return o[i].doc==doc;
 if(*count>=ALIASES||strlen(name)>=MAX_PATH)return 0;
 strcpy(o[*count].name,name);o[(*count)++].doc=doc;return 1;
}
static const char* blanks(const char*p,const char*end){while(p<end&&(*p==' '||*p=='\t'||*p=='\r'))p++;return p;}
/* The host already admits only literal dependencies from immutable snapshots.
 * Add exact lexical aliases for quoted ./ and ../ lookups which CIndex's
 * remapped file manager does not canonicalize if directories are absent.
 * An alias may point only at an already-open canonical doc in this epoch.
 * A missed exotic directive remains an ordinary missing-include diagnostic,
 * never a reason to grant real filesystem data. */
static int aliases_for(struct overlay*o,unsigned *count,unsigned index){
 const char *text=docs[o[index].doc].text,*p=text;
 const char *slash=strrchr(o[index].name,'/');if(!slash)return 0;
 size_t parent=(size_t)(slash-o[index].name)+1;
 while(*p){
  const char *end=strchr(p,'\n');if(!end)end=p+strlen(p);
  const char *at=blanks(p,end);p=*end?end+1:end;
  if(at>=end||*at++!='#')continue;
  at=blanks(at,end);
  static const char include[]="include";
  if((size_t)(end-at)<sizeof(include)-1||memcmp(at,include,sizeof(include)-1))continue;
  at+=sizeof(include)-1;at=blanks(at,end);
  if(at>=end||*at++!='"')continue;
  const char *stop=memchr(at,'"',(size_t)(end-at));if(!stop||stop==at)continue;
  size_t len=(size_t)(stop-at);if(parent+len>=MAX_PATH||at[0]=='/')continue;
  char raw[MAX_PATH],resolved[MAX_PATH];
  memcpy(raw,o[index].name,parent);memcpy(raw+parent,at,len);raw[parent+len]=0;
  if(!normalize(raw,resolved))continue;
  int d=find_path(resolved);if(d<0)continue;
  if(!append_alias(o,count,raw,(unsigned)d))return 0;
 }
 return 1;
}
static int make_overlays(struct overlay*o,unsigned*count){
 *count=0;for(unsigned i=0;i<doc_count;i++)if(!append_alias(o,count,docs[i].path,i))return 0;
 for(unsigned i=0;i<*count;i++)if(!aliases_for(o,count,i))return 0;
 return 1;
}
static void respond_prefix(struct out*o,int64_t id){out_put(o,"{\"jsonrpc\":\"2.0\",\"id\":");out_number(o,id);out_put(o,",\"result\":");}
static int error_response(int64_t id){
 struct out o;if(!out_init(&o,1024))return 0;
 out_put(&o,"{\"jsonrpc\":\"2.0\",\"id\":");out_number(&o,id);out_put(&o,",\"error\":{\"code\":-32603,\"message\":\"compiler diagnostics unavailable\"}}");
 int result=frame_write(&o);out_free(&o);return result;
}
static int point(const char*s,unsigned offset,unsigned*line,unsigned*column){
 size_t len=strlen(s);if(offset>len)return 0;
 if(offset<len&&((unsigned char)s[offset]&0xc0)==0x80)return 0;
 unsigned l=0,c=0;
 for(unsigned i=0;i<offset;i++){
  if(s[i]=='\r'){
   if(i+1<len&&s[i+1]=='\n'){
    if(i+1==offset)return 0; /* no LSP coordinate inside CRLF */
    ++i;
   }
   ++l;c=0;
  }else if(s[i]=='\n'){++l;c=0;}
  else ++c;
 }
 *line=l;*column=c;return 1;
}
/* Only offsets in the same CIndex file as the already identified admitted
 * overlay may become source coordinates. No filesystem access, source echo
 * or guessed identifier widths. A primary range includes its start, not
 * the first character after its end. A point insertion stays a point. */
struct span { unsigned a,b; };
static int byte_boundary(const char*s,size_t n,unsigned at){
 if(at>n)return 0;
 if(at<n&&((unsigned char)s[at]&0xc0)==0x80)return 0;
 return !(at>0&&at<n&&s[at-1]=='\r'&&s[at]=='\n');
}
static int source_span(struct CXSourceRange raw,void*primary,const char*s,size_t len,struct span*out){
 void *a=NULL,*b=NULL;unsigned start=0,end=0;
 api.expansion(api.range_start(raw),&a,NULL,NULL,&start);
 api.expansion(api.range_end(raw),&b,NULL,NULL,&end);
 if(a!=primary||b!=primary)return 0; /* secondary file, not the query */
 if(start>end||!byte_boundary(s,len,start)||!byte_boundary(s,len,end))return -1;
 *out=(struct span){start,end};return 1;
}
static int diagnostic_span(unit_t tu,void*d,struct CXSourceLocation loc,void*file,
                           const char*s,unsigned at,struct span*out){
 size_t len=strlen(s);unsigned fixes=api.fix_count(d),ranges=api.range_count(d);
 if(!byte_boundary(s,len,at)||fixes>32||ranges>32)return 0;
 *out=(struct span){at,at};
 for(unsigned i=0;i<fixes;i++){
  struct CXSourceRange raw;struct span v;
  struct CXString replacement=api.fix(d,i,&raw);
  const char*t=api.text(replacement);int nonempty=t&&t[0];
  api.drop_string(replacement);
  int valid=source_span(raw,file,s,len,&v);if(valid<0)return 0;
  if(valid&&nonempty&&v.a==at&&v.b==at)return 1;
 }
 int found=0;
 for(unsigned i=0;i<ranges;i++){
  struct span v;
  int valid=source_span(api.range(d,i),file,s,len,&v);if(valid<0)return 0;
  if(!valid)continue;
  if(v.a==at&&v.b==at){*out=v;return 1;}
  if(v.a<=at&&at<v.b&&(!found||v.b-v.a<out->b-out->a)){*out=v;found=1;}
 }
 if(found)return 1;
 /* Many Clang name-resolution diagnostics have no explicit source range.
  * Ask the compiler for the token at its location. Never select an adjacent
  * token just because Clang found one after whitespace or EOF. */
 struct CXToken*t=api.token(tu,loc);
 if(t){
  struct span v;int valid=source_span(api.token_extent(tu,*t),file,s,len,&v);
  api.drop_tokens(tu,t,1);if(valid<0)return 0;
  if(valid&&v.a<=at&&at<v.b){*out=v;return 1;}
 }
 /* With no attached range or token the compiler only supplied a point. */
 return 1;
}
/* CIndex exposes the compiler severity, not Clang's internal diagnostic ID.
 * Only its genuine fatal include/open failures with a complete known
 * diagnostic spelling may become an incomplete dependency-view signal.
 * User-authored #error/#warning messages have a different severity even
 * when they contain these same words verbatim. */
static int trailing(const char*msg,size_t n,const char*suffix,size_t min){
 size_t k=strlen(suffix);return n>min+k&&!memcmp(msg+n-k,suffix,k);
}
static int fatal_header_failure(enum CXDiagnosticSeverity sev,const char*msg,size_t n){
 if(sev!=CXDiagnostic_Fatal)return 0;
 if(msg[0]=='\''&&trailing(msg,n,"' file not found",1))return 1;
 static const char open[]="cannot open file '";
 size_t prefix=sizeof(open)-1;
 if(n<=prefix||memcmp(msg,open,prefix))return 0;
 return trailing(msg,n,"': Permission denied",prefix)||
        trailing(msg,n,"': Operation not permitted",prefix)||
        trailing(msg,n,"': No such file or directory",prefix);
}
static void row(struct out*o,unsigned line,unsigned col,unsigned eline,unsigned ecol,int severity,int dependency,const char*message){
 out_put(o,"{\"range\":{\"start\":{\"line\":");out_number(o,line);out_put(o,",\"character\":");out_number(o,col);
 out_put(o,"},\"end\":{\"line\":");out_number(o,eline);out_put(o,",\"character\":");out_number(o,ecol);
 out_put(o,"}},\"severity\":");out_number(o,severity);out_put(o,",\"source\":\"oms-clang-cindex\",\"code\":");
 out_string(o,dependency?"oms_cindex_header_view":"oms_cindex_diagnostic");
 out_put(o,",\"message\":");out_string(o,message);out_put(o,"}");
}
static int diagnostics(int64_t id,unsigned query){
 struct overlay *o=calloc(ALIASES,sizeof(*o));struct CXUnsavedFile files[ALIASES];unsigned count;
 if(!o||!make_overlays(o,&count)){free(o);return error_response(id);}
 for(unsigned i=0;i<count;i++)files[i]=(struct CXUnsavedFile){o[i].name,docs[o[i].doc].text,(unsigned long)strlen(docs[o[i].doc].text)};
 const char*args[24]={"-x",assets.cpp?"c++":"c",assets.cpp?"-std=c++17":"-std=c17","-fsyntax-only","-fno-modules","-nostdinc","-isysroot",assets.sdk};
 int argc=8;
 /* Apple's libc++ C wrappers must precede the compiler resource and SDK
  * C include directories so their include_next selects the right header.
  * All paths are the same already validated installed manifest. */
 if(assets.cpp){args[argc++]="-nostdinc++";for(size_t i=0;i<assets.cpp_count;i++){args[argc++]="-isystem";args[argc++]=assets.cpp_include[i];}}
 args[argc++]="-isystem";args[argc++]=assets.resource_include;
 args[argc++]="-isystem";args[argc++]=assets.sdk_include;args[argc++]="-ferror-limit=96";
 void *idx=api.index(1,0);unit_t tu=NULL;
 if(!idx||api.parse(idx,docs[query].path,args,argc,files,count,0,&tu)!=CXError_Success||!tu){
  if(tu)api.drop_unit(tu);
  if(idx)api.drop_index(idx);
  free(o);return error_response(id);
 }
 struct out out;
 if(!out_init(&out,512*1024)){api.drop_unit(tu);api.drop_index(idx);free(o);return 0;}
 respond_prefix(&out,id);out_put(&out,"{\"kind\":\"full\",\"items\":[");
 unsigned n=api.count(tu),emitted=0;int incomplete=n>MAX_DIAGS;
 for(unsigned i=0;i<n&&i<MAX_DIAGS;i++){
  void*d=api.diagnostic(tu,i);if(!d){incomplete=1;break;}
  enum CXDiagnosticSeverity sev=api.severity(d);
  if(sev>=CXDiagnostic_Warning){
   struct CXSourceLocation loc=api.location(d);
   void*file=NULL;unsigned line=0,col=0,offset=0;api.expansion(loc,&file,&line,&col,&offset);
   int doc=-1;
   if(file){
    struct CXString fn=api.filename(file);const char*name=api.text(fn);char normalized[MAX_PATH];
    if(name&&normalize(name,normalized))doc=find_path(normalized);
    api.drop_string(fn);
   }
   if(doc==(int)query){
    struct span v;unsigned eline,ecol;
    if(!diagnostic_span(tu,d,loc,file,docs[query].text,offset,&v)||
       !point(docs[query].text,v.a,&line,&col)||!point(docs[query].text,v.b,&eline,&ecol)){
      incomplete=1;api.drop_diagnostic(d);break;
    }
    struct CXString spelling=api.spelling(d);const char*msg=api.text(spelling);
    if(!msg){incomplete=1;api.drop_string(spelling);api.drop_diagnostic(d);break;}
    size_t m=strnlen(msg,1025);
    if(m>1024||!json_utf8_valid(msg,m)){incomplete=1;api.drop_string(spelling);api.drop_diagnostic(d);break;}
    int dependency=fatal_header_failure(sev,msg,m);
    /* Other fatal primary diagnostics are incomplete, but not a proven
     * missing/denied dependency. Return unavailable, never a false finding. */
    if(sev==CXDiagnostic_Fatal&&!dependency){incomplete=1;api.drop_string(spelling);api.drop_diagnostic(d);break;}
    if(emitted++)out_put(&out,",");
    row(&out,line,col,eline,ecol,sev>=CXDiagnostic_Error?1:2,dependency,msg);api.drop_string(spelling);
   }else if(!file&&sev>=CXDiagnostic_Error){
    /* A locationless compiler failure (for example the error-limit fatal)
     * is not evidence of a particular dependency. Reject the incomplete
     * result without inventing a source/header finding. */
    incomplete=1;api.drop_diagnostic(d);break;
   }else if(sev>=CXDiagnostic_Error){
    /* An admitted overlay OR a readable installed standard header may
     * develop a real error in the current source's semantic/preprocessor
     * context. Its coordinates are not current-document coordinates.
     * Reject the entire frame, including other current-source findings,
     * unless Clang actually identified a known fatal dependency failure. */
    int dependency=0;
    if(sev==CXDiagnostic_Fatal){
     struct CXString spelling=api.spelling(d);const char*msg=api.text(spelling);
     if(msg){size_t m=strnlen(msg,1025);dependency=m<=1024&&json_utf8_valid(msg,m)&&fatal_header_failure(sev,msg,m);}
     api.drop_string(spelling);
    }
    if(!dependency){incomplete=1;api.drop_diagnostic(d);break;}
    /* Only a proven nested missing/denied include is HeaderView. Its
     * typed sentinel is excluded by OMS before any source range is used. */
    if(emitted++)out_put(&out,",");
    row(&out,0,0,0,0,1,1,"missing or denied compiler dependency in admitted header view");
   }
  }
  api.drop_diagnostic(d);
 }
 out_put(&out,"]}}");api.drop_unit(tu);api.drop_index(idx);free(o);
 int result=incomplete||out.failed?error_response(id):frame_write(&out);out_free(&out);return result;
}
static int simple_response(int64_t id,const char*result){
 struct out o;if(!out_init(&o,4096))return 0;respond_prefix(&o,id);out_put(&o,result);out_put(&o,"}");int ok=frame_write(&o);out_free(&o);return ok;
}
int oms_clang_lsp(void){
 int initialized=0,shutdown=0,ok=1;
 while(ok){
  char*body=NULL;size_t n=0;int rc=frame_read(&body,&n);if(rc==0)break;if(rc<0){ok=0;break;}
  struct json j;
  if(!json_parse(&j,body,n)||!json_equal(&j,json_get(&j,0,"jsonrpc"),"2.0")){free(body);ok=0;break;}
  int method=json_get(&j,0,"method"),params=json_get(&j,0,"params"),td=json_get(&j,params,"textDocument");
  int64_t id=0;int have_id=json_integer(&j,json_get(&j,0,"id"),&id);
  if(json_equal(&j,method,"initialize")&&have_id&&!initialized){
   ok=simple_response(id,"{\"serverInfo\":{\"name\":\"oms-clang-cindex\",\"version\":\"1\"},\"capabilities\":{\"textDocumentSync\":1,\"positionEncoding\":\"utf-8\",\"diagnosticProvider\":{\"interFileDependencies\":true,\"workspaceDiagnostics\":false}}}");
   initialized=1;
  }else if(json_equal(&j,method,"initialized")&&initialized&&!have_id){}
  else if(json_equal(&j,method,"textDocument/didOpen")&&initialized&&!shutdown&&!have_id)ok=open_doc(&j,td);
  else if(json_equal(&j,method,"textDocument/didChange")&&initialized&&!shutdown&&!have_id)ok=change_doc(&j,td,json_get(&j,params,"contentChanges"));
  else if(json_equal(&j,method,"textDocument/didClose")&&initialized&&!shutdown&&!have_id){
   char *uri=json_string(&j,json_get(&j,td,"uri"),MAX_PATH*3);int i=uri?find_uri(uri):-1;free(uri);if(i>=0)close_doc((unsigned)i);
  }else if(json_equal(&j,method,"textDocument/diagnostic")&&initialized&&!shutdown&&have_id){
   char*uri=json_string(&j,json_get(&j,td,"uri"),MAX_PATH*3);int i=uri?find_uri(uri):-1;free(uri);
   ok=i>=0?diagnostics(id,(unsigned)i):error_response(id);
  }else if(json_equal(&j,method,"shutdown")&&initialized&&have_id){shutdown=1;ok=simple_response(id,"null");}
  else if(json_equal(&j,method,"exit")&&!have_id){free(body);break;}
  else if(have_id)ok=error_response(id);
  else if(!json_equal(&j,method,"$/cancelRequest"))ok=0;
  free(body);
 }
 while(doc_count)close_doc(doc_count-1);
 return ok?0:25;
}
