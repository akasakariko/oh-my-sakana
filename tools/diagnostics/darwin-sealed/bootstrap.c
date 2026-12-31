/* Minimal trusted macOS loader. Direct dependencies must be only libSystem;
 * no compiler code/constructors mapped and no stdin read until sandbox_init.
 * Build/sign as a fixed normal-install artifact, not an executable supplied
 * by a project, a mutable temp image, or a general sandbox launcher. */
#define _DARWIN_C_SOURCE 1
#include "bootstrap.h"
#include "ports.h"
#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <sandbox.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/proc_info.h>
#include <sys/wait.h>
#include <unistd.h>

#define READY_FD 3
static const char ready[] = "OMSSEAL1";

extern char **environ;

static int exact_descriptors(int with_control) {
    struct proc_fdinfo fds[8] = {0};
    int expected = with_control ? 4 : 3;
    int length = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, fds, (int)sizeof(fds));
    if (length != (int)(expected * sizeof(fds[0]))) return 0;
    unsigned mask = 0;
    for (int i=0; i<expected; ++i) {
        int fd = fds[i].proc_fd;
        if (fd<0 || fd>=expected || (fd!=2 && fds[i].proc_fdtype!=PROX_FDTYPE_PIPE))
            return 0;
        mask |= 1u << fd;
    }
    return mask == ((1u << expected)-1u);
}
static int root_data_denied(void) {
    int fd = open("/", O_RDONLY | O_DIRECTORY);
    if (fd>=0) { close(fd); return 0; }
    return errno==EACCES || errno==EPERM;
}
static int execution_denied(void) {
    pid_t pid = fork();
    if (pid==0) _exit(24);
    if (pid>0) { (void)waitpid(pid,NULL,0); return 0; }
    if (errno!=EPERM && errno!=EACCES) return 0;
    char *const args[]={(char *)"/usr/bin/true",NULL};
    char *const empty[]={NULL};
    execve(args[0],args,empty);
    return errno==EPERM || errno==EACCES;
}
static int self_seal(const char *profile) {
    const char first[]="(version 1)\n(deny default)\n";
    const char last[]="(deny process-exec process-fork)\n";
    size_t n=strlen(profile), tail=sizeof(last)-1;
    if (n<sizeof(first)+tail || n>128*1024 || strncmp(profile,first,sizeof(first)-1) ||
        memcmp(profile+n-tail,last,tail)) return 0;
    char *error=NULL;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    int rc=sandbox_init(profile,0,&error);
    if(error) sandbox_free_error(error); /* never emit raw policy or paths */
#pragma clang diagnostic pop
    return rc==0 && exact_descriptors(1) && root_data_denied() && execution_denied();
}
/* Before protocol input, a rejected audit may end the process with
 * a finite local category. No Mach status, names, addresses or payloads are
 * emitted; the receipt remains unavailable on every failure. */
static int port_audit_exit(int after){
    enum oms_port_audit result=oms_sealed_ports();
    return result==OMS_PORTS_OK?0:(after?OMS_PORTS_AFTER_EXIT_BASE:OMS_PORTS_BEFORE_EXIT_BASE)+(int)result;
}
static int confirm_ready(void) {
    /* A separate ephemeral pipe, never stdout, provides the seal receipt.
     * Check constructors did not leave descriptors before issuing it. */
    if (!exact_descriptors(1) || write(READY_FD,ready,sizeof(ready)-1)!=(ssize_t)(sizeof(ready)-1))
        return 0;
    return close(READY_FD)==0 && exact_descriptors(0);
}
#ifndef OMS_STATIC_PEER_LANE
static int read_fixed(char *buf,size_t len) {
    while(len) {
        ssize_t n=read(0,buf,len); if(n<0&&errno==EINTR) continue;
        if(n<=0)return 0;
        buf+=n;len-=(size_t)n;
    }
    return 1;
}
static int probe(void) {
    char bytes[8];
    if(!read_fixed(bytes,sizeof(bytes)) || memcmp(bytes,"OMS-LSP\n",8) ||
       write(1,bytes,8)!=8)return 25;
    char trailing;
    return read(0,&trailing,1)==0 ? 0 : 25;
}
#include "bootstrap_args.h"

#endif
#ifdef OMS_STATIC_PEER_LANE
/* This symbol is resolved at normal link time inside the same signed
 * executable image. The packaging/host audit rejects any compiler init
 * function before C main. Code is mapped but never invoked before seal. */
extern int oms_diagnostic_lsp_v1(void);
#endif
int main(int argc,char **argv) {
    if(argc<3 || getuid()==0 || geteuid()!=getuid() || getgid()==0 ||
       getegid()!=getgid() || issetugid() || (environ && environ[0]) || !exact_descriptors(1))
        return 20;
#ifdef OMS_STATIC_PEER_LANE
    if(argc!=3 || strcmp(argv[1],OMS_STATIC_PEER_LANE))return 20;
    if(!self_seal(argv[2]))return 21;
    int port_status=port_audit_exit(0);
    if(port_status)return port_status;
    if(!confirm_ready())return 23;
    return oms_diagnostic_lsp_v1();
#else
    int clang=!strcmp(argv[1],"c")||!strcmp(argv[1],"cpp");
    int is_probe=!strcmp(argv[1],"probe");
    if(!clang&&!is_probe)return 20;
    struct oms_clang_assets assets={0};
    char libcxx[OMS_ASSET_PATH_CAP];
    if(clang){
        if(!oms_clang_arguments(argc,argv,&assets,libcxx))return 20;
    }else if(argc!=3)return 20;
    if(!self_seal(argv[2]))return 21;
    int port_status=port_audit_exit(0);
    if(port_status)return port_status;
    if(clang&&!oms_clang_prepare(&assets))return 22;
    if(clang){port_status=port_audit_exit(1);if(port_status)return port_status;}
    if(!confirm_ready())return 23;
    return is_probe?probe():oms_clang_lsp();
#endif
}
