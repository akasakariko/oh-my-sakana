/* Audit only the currently owned task's inherited Mach rights after the
 * kernel seal and before any peer entry, compiler image or source. Standard
 * self task/thread and unprivileged host rights are intrinsic. Do not accept
 * an inherited bootstrap service capability, registered service ports,
 * exception destinations, or any other ambient send/receive capability.
 * No additional Mach permission is requested by this code. */
#define __STDC_WANT_LIB_EXT1__ 1
#define _DARWIN_C_SOURCE 1
#include "ports.h"
#include <mach/mach.h>
#include <mach/task_special_ports.h>
#include <mach/exception_types.h>
#include <mach/mig.h>
#include <mach_debug/ipc_info.h>
#include <string.h>
#include <stddef.h>
#include <limits.h>

static void drop_array(mach_port_t self, const void *p, mach_msg_type_number_t n, size_t width) {
    if (p && n) (void)vm_deallocate(self, (vm_address_t)p, (vm_size_t)n * width);
}
static enum oms_port_audit remove_bootstrap(mach_port_t self) {
    mach_port_t port=MACH_PORT_NULL;
    if(task_get_special_port(self,TASK_BOOTSTRAP_PORT,&port)!=KERN_SUCCESS)return OMS_PORTS_BOOTSTRAP_QUERY;
    if(port==MACH_PORT_NULL)return OMS_PORTS_OK;
    /* Remove a capability from our own task; never look up or contact any
     * bootstrap service. The returned reference shares the task namespace. */
    if(port==self||task_set_special_port(self,TASK_BOOTSTRAP_PORT,MACH_PORT_NULL)!=KERN_SUCCESS){
        (void)mach_port_deallocate(self,port);return OMS_PORTS_BOOTSTRAP_REDUCE;
    }
    mach_port_urefs_t refs=0;
    if(mach_port_get_refs(self,port,MACH_PORT_RIGHT_SEND,&refs)!=KERN_SUCCESS||
       !refs||refs>INT_MAX||mach_port_mod_refs(self,port,MACH_PORT_RIGHT_SEND,-(mach_port_delta_t)refs)!=KERN_SUCCESS)
        return OMS_PORTS_BOOTSTRAP_REDUCE;
    mach_port_t check=MACH_PORT_NULL;
    if(task_get_special_port(self,TASK_BOOTSTRAP_PORT,&check)!=KERN_SUCCESS)return OMS_PORTS_BOOTSTRAP_RECHECK;
    if(check!=MACH_PORT_NULL){(void)mach_port_deallocate(self,check);return OMS_PORTS_BOOTSTRAP_RECHECK;}
    return OMS_PORTS_OK;
}
/* XNU task_special_ports.h defines inherited slots outside the IPC
 * namespace. Never use task access/debug/resource-notify rights. */
#if defined(TASK_ACCESS_PORT) && defined(TASK_DEBUG_CONTROL_PORT) && defined(TASK_RESOURCE_NOTIFY_PORT)
static enum oms_port_audit empty_special_slot(mach_port_t self,int which,
                                               enum oms_port_audit unavailable,enum oms_port_audit present){
    mach_port_t port=MACH_PORT_NULL;
    if(task_get_special_port(self,which,&port)!=KERN_SUCCESS)return unavailable;
    if(port!=MACH_PORT_NULL){(void)mach_port_deallocate(self,port);return present;}
    return OMS_PORTS_OK;
}
#endif
static enum oms_port_audit unsupported_special_slots_empty(mach_port_t self){
#if defined(TASK_ACCESS_PORT) && defined(TASK_DEBUG_CONTROL_PORT) && defined(TASK_RESOURCE_NOTIFY_PORT)
    enum oms_port_audit result=empty_special_slot(self,TASK_ACCESS_PORT,OMS_PORTS_ACCESS_QUERY,OMS_PORTS_ACCESS_PRESENT);
    if(result!=OMS_PORTS_OK)return result;
    result=empty_special_slot(self,TASK_DEBUG_CONTROL_PORT,OMS_PORTS_DEBUG_QUERY,OMS_PORTS_DEBUG_PRESENT);
    if(result!=OMS_PORTS_OK)return result;
    return empty_special_slot(self,TASK_RESOURCE_NOTIFY_PORT,OMS_PORTS_RESOURCE_QUERY,OMS_PORTS_RESOURCE_PRESENT);
#else
    (void)self;return OMS_PORTS_SLOT_DEFINITIONS; /* unavailable evidence is not ordinary privilege */
#endif
}
/* XNU ipc_info.h IPC_OTYPE_HOST is the nonprivileged host object type;
 * HOST_PRIV is a different type. mach_host_self alone reads the inherited
 * slot, so cannot establish this distinction. Ask the kernel only about
 * this exact own existing host slot. The ABI's mandatory address output
 * is never read, inspected, logged or exported and discarded immediately. */
static enum oms_port_audit ordinary_host(mach_port_t self,mach_port_t *proven){
    mach_port_t host=MACH_PORT_NULL;
    if(task_get_special_port(self,TASK_HOST_PORT,&host)!=KERN_SUCCESS||!MACH_PORT_VALID(host))return OMS_PORTS_HOST_SLOT;
    if(host==self){(void)mach_port_deallocate(self,host);return OMS_PORTS_HOST_TYPE;}
    ipc_info_object_type_t kind=IPC_OTYPE_NONE;
    mach_vm_address_t discarded=0;
    kern_return_t result=mach_port_kobject(self,host,&kind,&discarded);
    /* Apple's documented C11 Annex K memset_s is not elidable. No
     * inspection of the ABI-mandated address, including on error. */
    int cleared=memset_s(&discarded,sizeof(discarded),0,sizeof(discarded));
    if(cleared!=0||result!=KERN_SUCCESS){
        (void)mach_port_deallocate(self,host);return OMS_PORTS_HOST_PROOF;
    }
    if(kind!=IPC_OTYPE_HOST){
        (void)mach_port_deallocate(self,host);return OMS_PORTS_HOST_TYPE;
    }
    *proven=host;
    return OMS_PORTS_OK;
}
static enum oms_port_audit no_registered_ports(mach_port_t self) {
    mach_port_array_t ports=NULL;
    mach_msg_type_number_t n=0;
    if(mach_ports_lookup(self,&ports,&n)!=KERN_SUCCESS)return OMS_PORTS_REGISTERED_QUERY;
    if(n>128){drop_array(self,ports,n,sizeof(*ports));return OMS_PORTS_REGISTERED_QUERY;}
    enum oms_port_audit result=OMS_PORTS_OK;
    for(mach_msg_type_number_t i=0;i<n;i++){
        if(ports[i]!=MACH_PORT_NULL){result=OMS_PORTS_REGISTERED_PRESENT;(void)mach_port_deallocate(self,ports[i]);}
    }
    drop_array(self,ports,n,sizeof(*ports));
    return result;
}
static enum oms_port_audit no_exception_ports(mach_port_t self) {
    exception_mask_t masks[EXC_TYPES_COUNT];
    mach_port_t ports[EXC_TYPES_COUNT];
    exception_behavior_t behavior[EXC_TYPES_COUNT];
    thread_state_flavor_t flavor[EXC_TYPES_COUNT];
    mach_msg_type_number_t count=EXC_TYPES_COUNT;
    if(task_get_exception_ports(self,EXC_MASK_ALL,masks,&count,ports,behavior,flavor)!=KERN_SUCCESS
       ||count>EXC_TYPES_COUNT)return OMS_PORTS_EXCEPTION_QUERY;
    enum oms_port_audit result=OMS_PORTS_OK;
    for(mach_msg_type_number_t i=0;i<count;i++)if(ports[i]!=MACH_PORT_NULL){
        result=OMS_PORTS_EXCEPTION_PRESENT;(void)mach_port_deallocate(self,ports[i]);
    }
    return result;
}
/* Apple's libsyscall/mach/mig_reply_port.c uses a per-current-thread
 * cached MPO_REPLY_PORT for synchronous own-task RPC. mach_port_names
 * itself needs it. Accept exactly this identity, with RECEIVE only;
 * arbitrary receive, send-once, port-set or extra rights stay forbidden. */
static enum oms_port_audit allowed_rights(const mach_port_name_t*names,const mach_port_type_t*types,
                         mach_msg_type_number_t count,mach_port_t self,
                         mach_port_t thread,mach_port_t host,mach_port_t reply){
    unsigned seen_reply=0;
    if(reply==MACH_PORT_NULL||reply==self||reply==thread||reply==host)return OMS_PORTS_REPLY_IDENTITY;
    for(mach_msg_type_number_t i=0;i<count;i++){
        mach_port_type_t type=types[i];
        if(names[i]==reply){
            if(type!=MACH_PORT_TYPE_RECEIVE||seen_reply++)return OMS_PORTS_REPLY_SHAPE;
            continue;
        }
        if(type&(MACH_PORT_TYPE_RECEIVE|MACH_PORT_TYPE_SEND_ONCE|MACH_PORT_TYPE_PORT_SET))return OMS_PORTS_AMBIENT_RIGHT;
        if((type&MACH_PORT_TYPE_SEND)&&names[i]!=self&&names[i]!=thread&&names[i]!=host)return OMS_PORTS_AMBIENT_RIGHT;
        if(!(type&(MACH_PORT_TYPE_SEND|MACH_PORT_TYPE_DEAD_NAME)))return OMS_PORTS_AMBIENT_RIGHT;
    }
    return seen_reply==1?OMS_PORTS_OK:OMS_PORTS_REPLY_ABSENT;
}
enum oms_port_audit oms_sealed_ports(void) {
    mach_port_t self=mach_task_self();
    enum oms_port_audit result=remove_bootstrap(self);
    if(result!=OMS_PORTS_OK)return result;
    result=unsupported_special_slots_empty(self);
    if(result!=OMS_PORTS_OK)return result;
    result=no_registered_ports(self);
    if(result!=OMS_PORTS_OK)return result;
    result=no_exception_ports(self);
    if(result!=OMS_PORTS_OK)return result;
    mach_port_t thread=mach_thread_self(), host=MACH_PORT_NULL;
    result=ordinary_host(self,&host);
    if(thread==MACH_PORT_NULL||result!=OMS_PORTS_OK){
        if(thread!=MACH_PORT_NULL)(void)mach_port_deallocate(self,thread);
        if(host!=MACH_PORT_NULL)(void)mach_port_deallocate(self,host);
        return thread==MACH_PORT_NULL?OMS_PORTS_THREAD:result;
    }
    mach_port_t reply=mig_get_reply_port();
    mach_port_name_array_t names=NULL;
    mach_port_type_array_t types=NULL;
    mach_msg_type_number_t names_n=0,types_n=0;
    kern_return_t rc=mach_port_names(self,&names,&names_n,&types,&types_n);
    int ok=rc==KERN_SUCCESS&&names_n==types_n&&names_n<=128;
    result=ok?allowed_rights(names,types,names_n,self,thread,host,reply):OMS_PORTS_ENUMERATION;
    if(rc==KERN_SUCCESS){
        drop_array(self,names,names_n,sizeof(*names));drop_array(self,types,types_n,sizeof(*types));
    }
    (void)mach_port_deallocate(self,thread);(void)mach_port_deallocate(self,host);
    return result;
}
