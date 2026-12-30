/* A deliberately small, bounded JSON/LSP codec for the trusted compiler
 * companion. No files, configuration, shell commands or external parsers. */
#include "json.h"
#include <ctype.h>
#include <errno.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#define MAX_FRAME (2u*1024u*1024u)
#define MAX_DEPTH 32
static void space(struct json *j){while(j->at<j->n&&strchr(" \r\n\t",j->s[j->at]))j->at++;}
static int hex(unsigned char c){
 if(c>='0'&&c<='9')return c-'0';
 if(c>='a'&&c<='f')return c-'a'+10;
 if(c>='A'&&c<='F')return c-'A'+10;
 return -1;
}
static int quoted(struct json *j){
 ++j->at;
 while(j->at<j->n){
  unsigned char c=(unsigned char)j->s[j->at++];
  if(c=='"')return 1;
  if(c<0x20)return 0;
  if(c=='\\'){
   if(j->at>=j->n)return 0;
   c=(unsigned char)j->s[j->at++];
   if(c=='u'){for(int i=0;i<4;i++)if(j->at>=j->n||hex((unsigned char)j->s[j->at++])<0)return 0;}
   else if(!strchr("\\\"/bfnrt",c))return 0;
  }
 }
 return 0;
}
static int value(struct json *j,int depth){
 space(j);if(depth>MAX_DEPTH||j->count>=OMS_JSON_TOKENS||j->at>=j->n)return -1;
 int i=j->count++;struct jt *t=&j->t[i];t->lo=j->at;
 unsigned char c=(unsigned char)j->s[j->at];
 if(c=='{'||c=='['){
  int obj=c=='{';t->kind=obj?J_OBJ:J_ARR;++j->at;space(j);
  c=obj?'}':']';
  if(j->at>=j->n)return -1;
  if(j->s[j->at]!=c){
   for(;;){
    if(obj){
     if(j->at>=j->n||j->s[j->at]!='"'||value(j,depth+1)<0)return -1;
     space(j);if(j->at>=j->n||j->s[j->at++]!=':')return -1;
    }
    if(value(j,depth+1)<0)return -1;
    space(j);if(j->at>=j->n)return -1;
    if(j->s[j->at]==c)break;
    if(j->s[j->at++]!=',')return -1;
    space(j);
   }
  }
  ++j->at;
 }else if(c=='"'){
  t->kind=J_STR;if(!quoted(j))return -1;
 }else if(c=='-'||(c>='0'&&c<='9')){
  t->kind=J_NUM;
  if(c=='-')++j->at;
  if(j->at>=j->n)return -1;
  if(j->s[j->at]=='0')++j->at;
  else{if(j->s[j->at]<'1'||j->s[j->at]>'9')return -1;while(j->at<j->n&&isdigit((unsigned char)j->s[j->at]))++j->at;}
  if(j->at<j->n&&j->s[j->at]=='.'){++j->at;if(j->at>=j->n||!isdigit((unsigned char)j->s[j->at]))return -1;while(j->at<j->n&&isdigit((unsigned char)j->s[j->at]))++j->at;}
  if(j->at<j->n&&(j->s[j->at]=='e'||j->s[j->at]=='E')){++j->at;if(j->at<j->n&&(j->s[j->at]=='+'||j->s[j->at]=='-'))++j->at;if(j->at>=j->n||!isdigit((unsigned char)j->s[j->at]))return -1;while(j->at<j->n&&isdigit((unsigned char)j->s[j->at]))++j->at;}
 }else{
  t->kind=J_ATOM;
  const char *a=c=='t'?"true":c=='f'?"false":c=='n'?"null":NULL;
  if(!a||strlen(a)>j->n-j->at||memcmp(j->s+j->at,a,strlen(a)))return -1;
  j->at+=strlen(a);
 }
 t->hi=j->at;t->next=j->count;return i;
}
int json_parse(struct json *j,const char *s,size_t n){
 memset(j,0,sizeof(*j));j->s=s;j->n=n;
 if(!n||memchr(s,0,n)||value(j,0)!=0)return 0;
 space(j);return j->at==n;
}
static int valid(const struct json*j,int i,enum jkind k){return i>=0&&i<j->count&&j->t[i].kind==k;}
int json_equal(const struct json*j,int i,const char*s){
 if(!valid(j,i,J_STR))return 0;
 size_t n=j->t[i].hi-j->t[i].lo-2;
 return n==strlen(s)&&!memcmp(j->s+j->t[i].lo+1,s,n);
}
int json_get(const struct json*j,int i,const char*key){
 if(!valid(j,i,J_OBJ))return -1;
 int found=-1;
 for(int a=i+1;a<j->t[i].next;){
  if(!valid(j,a,J_STR))return -1;
  int b=a+1;if(b>=j->t[i].next)return -1;
  if(json_equal(j,a,key)){if(found!=-1)return -1;found=b;}
  a=j->t[b].next;
 }
 return found;
}
int json_first(const struct json*j,int i){
 return valid(j,i,J_ARR)&&i+1<j->t[i].next?i+1:-1;
}
static int utf8_emit(char *out,uint32_t cp){
 if(!cp||cp>0x10ffff||(cp>=0xd800&&cp<=0xdfff))return 0;
 if(cp<0x80){out[0]=(char)cp;return 1;}
 if(cp<0x800){out[0]=(char)(0xc0|(cp>>6));out[1]=(char)(0x80|(cp&63));return 2;}
 if(cp<0x10000){out[0]=(char)(0xe0|(cp>>12));out[1]=(char)(0x80|((cp>>6)&63));out[2]=(char)(0x80|(cp&63));return 3;}
 out[0]=(char)(0xf0|(cp>>18));out[1]=(char)(0x80|((cp>>12)&63));out[2]=(char)(0x80|((cp>>6)&63));out[3]=(char)(0x80|(cp&63));return 4;
}
static int utf8_width(const unsigned char *s,size_t n){
 unsigned c=s[0];if(c<0x80)return c?1:0;
 unsigned w=c>=0xc2&&c<=0xdf?2:c>=0xe0&&c<=0xef?3:c>=0xf0&&c<=0xf4?4:0;
 if(!w||w>n)return 0;
 for(unsigned i=1;i<w;i++)if((s[i]&0xc0)!=0x80)return 0;
 if((c==0xe0&&s[1]<0xa0)||(c==0xed&&s[1]>=0xa0)||(c==0xf0&&s[1]<0x90)||(c==0xf4&&s[1]>=0x90))return 0;
 return (int)w;
}
int json_utf8_valid(const char*s,size_t n){
 size_t at=0;
 while(at<n){int w=utf8_width((const unsigned char*)s+at,n-at);if(!w)return 0;at+=(size_t)w;}
 return 1;
}
char *json_string(const struct json*j,int i,size_t cap){
 if(!valid(j,i,J_STR))return NULL;
 size_t at=j->t[i].lo+1,end=j->t[i].hi-1;
 if(end-at>cap*6u)return NULL;
 char *out=malloc(end-at+1);if(!out)return NULL;
 size_t n=0;
 while(at<end){
  unsigned char c=(unsigned char)j->s[at++];
  if(c=='\\'){
   if(at>=end)goto fail;
   c=(unsigned char)j->s[at++];
   if(c=='u'){
    if(end-at<4)goto fail;
    uint32_t cp=0;
    for(int k=0;k<4;k++){int h=hex((unsigned char)j->s[at++]);if(h<0)goto fail;cp=(cp<<4)|(unsigned)h;}
    if(cp>=0xd800&&cp<=0xdbff){
     if(end-at<6||j->s[at++]!='\\'||j->s[at++]!='u')goto fail;
     uint32_t low=0;for(int k=0;k<4;k++){int h=hex((unsigned char)j->s[at++]);if(h<0)goto fail;low=(low<<4)|(unsigned)h;}
     if(low<0xdc00||low>0xdfff)goto fail;
     cp=0x10000u+((cp-0xd800u)<<10)+(low-0xdc00u);
    }
    int w=utf8_emit(out+n,cp);if(!w)goto fail;n+=(size_t)w;
   }else{
    switch(c){case 'b':c='\b';break;case 'f':c='\f';break;case 'n':c='\n';break;case 'r':c='\r';break;case 't':c='\t';break;case '"':case '\\':case '/':break;default:goto fail;}
    out[n++]=(char)c;
   }
  }else if(c<0x80){out[n++]=(char)c;}
  else{
   --at;int w=utf8_width((const unsigned char*)j->s+at,end-at);if(!w)goto fail;
   memcpy(out+n,j->s+at,(size_t)w);n+=(size_t)w;at+=(size_t)w;
  }
  if(n>cap)goto fail;
 }
 out[n]=0;return out;
fail:free(out);return NULL;
}
int json_integer(const struct json*j,int i,int64_t*out){
 if(!valid(j,i,J_NUM))return 0;
 size_t n=j->t[i].hi-j->t[i].lo;if(n>=24)return 0;
 char b[24];memcpy(b,j->s+j->t[i].lo,n);b[n]=0;
 char*end;errno=0;intmax_t v=strtoimax(b,&end,10);
 if(errno||*end)return 0;
 *out=(int64_t)v;return 1;
}
int out_init(struct out *o,size_t cap){o->data=malloc(cap);o->n=0;o->cap=cap;o->failed=!o->data;return !o->failed;}
static void put_n(struct out*o,const char*s,size_t n){if(o->failed||n>o->cap-o->n){o->failed=1;return;}memcpy(o->data+o->n,s,n);o->n+=n;}
void out_put(struct out*o,const char*s){put_n(o,s,strlen(s));}
void out_number(struct out*o,int64_t v){char b[32];int n=snprintf(b,sizeof(b),"%" PRId64,v);if(n<0||(size_t)n>=sizeof(b)){o->failed=1;return;}put_n(o,b,(size_t)n);}
void out_string(struct out*o,const char*s){
 out_put(o,"\"");
 size_t left=strlen(s);
 while(left){
  unsigned char c=(unsigned char)*s;
  if(c=='"'||c=='\\'){char b[2]={'\\',(char)c};put_n(o,b,2);++s;--left;}
  else if(c<0x20){char b[7];snprintf(b,sizeof(b),"\\u%04x",c);put_n(o,b,6);++s;--left;}
  else {int w=utf8_width((const unsigned char*)s,left);if(!w){out_put(o,"\\ufffd");++s;--left;}else{put_n(o,s,(size_t)w);s+=w;left-=(size_t)w;}}
 }
 out_put(o,"\"");
}
void out_free(struct out*o){free(o->data);memset(o,0,sizeof(*o));}
static int read_n(char*p,size_t n){while(n){ssize_t r=read(0,p,n);if(r<0&&errno==EINTR)continue;if(r<=0)return 0;p+=r;n-=(size_t)r;}return 1;}
static int write_n(const char*p,size_t n){while(n){ssize_t r=write(1,p,n);if(r<0&&errno==EINTR)continue;if(r<=0)return 0;p+=r;n-=(size_t)r;}return 1;}
int frame_read(char**body,size_t*n){
 char line[256];size_t used=0,total=0,len=0;int have=0;
 for(;;){
  char c;ssize_t r=read(0,&c,1);if(r<0&&errno==EINTR)continue;if(r==0&&total==0)return 0;if(r!=1||++total>4096||used>=sizeof(line)-1)return -1;
  line[used++]=c;
  if(c!='\n')continue;
  if(used<2||line[used-2]!='\r')return -1;
  line[used-2]=0;
  if(used==2)break;
  const char prefix[]="Content-Length: ";
  if(strncmp(line,prefix,sizeof(prefix)-1)||have)return -1;
  const char *p=line+sizeof(prefix)-1;if(!*p)return -1;
  for(;*p;p++){if(*p<'0'||*p>'9'||len>(MAX_FRAME-(unsigned)(*p-'0'))/10)return -1;len=len*10+(unsigned)(*p-'0');}
  have=1;used=0;
 }
 if(!have||len==0||len>MAX_FRAME)return -1;
 *body=malloc(len+1);if(!*body)return -1;
 if(!read_n(*body,len)){free(*body);*body=NULL;return -1;}(*body)[len]=0;*n=len;return 1;
}
int frame_write(const struct out*o){
 char header[64];int n=snprintf(header,sizeof(header),"Content-Length: %zu\r\n\r\n",o->n);
 return !o->failed&&o->n&&n>0&&(size_t)n<sizeof(header)&&write_n(header,(size_t)n)&&write_n(o->data,o->n);
}
