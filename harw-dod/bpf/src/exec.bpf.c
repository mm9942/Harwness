#include "harw_dod_wire_v1.h"

/* A BTF tracepoint receives the tracepoint arguments as u64 context slots:
 * task, old_pid, bprm.  `bprm->filename` is the field the sched trace event
 * itself copies; its offset comes from the target kernel's BTF (CO-RE), never
 * from a guessed layout.  If the pointer cannot be read it stays NULL and
 * hwd_emit_exec reports the path as unavailable, not as empty.  Attaching
 * needs no access to the kernel's trace directory. */
SEC("tp_btf/sched_process_exec")
int dod_sched_process_exec(unsigned long long *ctx)
{
    const struct linux_binprm *bprm = (const struct linux_binprm *)(unsigned long)ctx[2];
    const char *filename = 0;

    (void)bpf_probe_read_kernel(&filename, sizeof(filename), &bprm->filename);
    return hwd_emit_exec(filename);
}

char LICENSE[] SEC("license") = "Dual BSD/GPL";
