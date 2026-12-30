/* Build-time only, deliberately not compiled into the installed Go/SourceKit peer. */
#include "bridge.h"
#include <string.h>
#include <stdio.h>
int main(void) {
    const char source[] = "let value: Int = 1\n";
    if (!oms_sk_start()) { fputs("Unable to initialize the fixed in-process SourceKit library.\n",stderr); return 1; }
    oms_sk_report *r=oms_sk_analyze(source, strlen(source), 1);
    int result=r && oms_sk_count(r)==0 ? 0 : 2;
    if (result && r) {
        fprintf(stderr, "The signed Swift standard library produced %ld diagnostics for the fixed sample.\n", oms_sk_count(r));
        for(long i=0;i<oms_sk_count(r) && i<3;i++) {
            struct oms_sk_finding d;
            if(oms_sk_entry(r,(size_t)i,&d)) fprintf(stderr,"stdlib prerequisite: %.*s\n",(int)d.size,d.message);
        }
    } else if(result) {fputs("SourceKit could not verify its fixed standard-library inputs.\n",stderr);}
    oms_sk_free(r);oms_sk_stop();return result;
}
