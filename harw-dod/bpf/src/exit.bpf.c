#include "harw_dod_wire_v1.h"

/* Exit identity comes exclusively from helpers in the exiting task context.
 * The BTF tracepoint arguments are not read, so a kernel that adds one does
 * not affect this v1 event.  Attaching needs no trace directory. */
SEC("tp_btf/sched_process_exit")
int dod_sched_process_exit(void *ctx)
{
    (void)ctx;
    return hwd_emit_exit();
}

char LICENSE[] SEC("license") = "Dual BSD/GPL";
