/* Native test-only archive entry for the ordinary same-image static path.
 * Not a library, not included in normal executable installation inventory.
 * A native harness must wait for the same FD3 READY before these bytes. */
#include <errno.h>
#include <string.h>
#include <unistd.h>
int oms_diagnostic_lsp_v1(void) {
    char bytes[8];size_t at=0;
    while(at<sizeof(bytes)){
        ssize_t n=read(0,bytes+at,sizeof(bytes)-at);
        if(n<0&&errno==EINTR)continue;
        if(n<=0)return 1;
        at+=(size_t)n;
    }
    if(memcmp(bytes,"OMS-LSP\n",8)||write(1,bytes,8)!=8)return 1;
    char trailing;
    return read(0,&trailing,1)==0?0:1;
}
