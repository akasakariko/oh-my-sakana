/* Build-time only, deliberately not compiled into the installed Go/SourceKit peer. */
#include "bridge.h"
#include <string.h>
#include <stdio.h>
#ifdef __linux__
#include "linux_offline_probe.h"
#endif
int main(void) {
#ifdef __linux__
    if (!oms_bootstrap_socket_denied() || !oms_bootstrap_file_view()) {
        fputs("Swift bootstrap confinement proof failed.\n", stderr);
        return 3;
    }
    fputs("Swift bootstrap: sockets denied, isolated read-only file view, private cache writable.\n", stdout);
#endif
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
