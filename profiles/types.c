// SPDX-License-Identifier: GPL-2.0
// Not run anywhere. Built inside a kernel tree with a guest kernel's own configuration, only so that the compiler
// writes down how that kernel lays out the types cold-read follows. See profiles/make.sh.
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/sched/mm.h>
#include <linux/sched/task_stack.h>
#include <linux/mm_types.h>
#include <linux/maple_tree.h>
#include <linux/xarray.h>
#include <linux/fs.h>
#include <linux/fdtable.h>
#include <linux/filelock.h>
#include <linux/file.h>
#include <linux/dcache.h>
#include <linux/mount.h>
#include <linux/nsproxy.h>
#include <linux/pid_namespace.h>
#include <linux/utsname.h>
#include <linux/cred.h>
#include <linux/pagemap.h>
#include <linux/swap.h>
#include <linux/net.h>
#include <linux/module.h>
#include <linux/pipe_fs_i.h>
#include <linux/ptrace.h>
#include <net/sock.h>
#include <net/inet_sock.h>
#include <net/inet_connection_sock.h>
#include <net/af_unix.h>
#include <asm/processor.h>
#include <asm/ptrace.h>
#ifdef CONFIG_X86
#include <asm/fpu/types.h>
#endif
#include "../fs/mount.h"
#include "futex/futex.h"
#include "../mm/slab.h"

struct cold_read_types {
	struct task_struct *task; struct signal_struct *signal; struct sighand_struct *sighand; struct mm_struct *mm;
	struct vm_area_struct *vma; struct maple_node *maple; struct maple_tree *tree; struct xa_node *xa; struct xarray *xarray;
	struct file *file; struct files_struct *files; struct fdtable *fdt; struct fs_struct *fs; struct dentry *dentry; struct inode *inode;
	struct address_space *mapping; struct super_block *sb; struct file_system_type *fstype; struct mount *mount; struct vfsmount *vfsmount;
	struct nsproxy *nsproxy; struct pid *pid; struct upid *upid; struct pid_namespace *pidns; struct uts_namespace *uts; struct cred *cred;
	struct page *page; struct folio *folio; struct socket *socket; struct socket_alloc *socket_alloc; struct sock *sock; struct inet_sock *inet;
	struct ipv6_pinfo *inet6; struct unix_sock *unix_sock; struct unix_address *unix_address; struct pipe_inode_info *pipe; struct pt_regs *regs; struct thread_struct *thread;
	struct file_lock_context *locks; struct file_lock_core *lock;
	struct slab *slab; struct kmem_cache *cache;
	struct thread_info *info; struct module *module; struct futex_q *futex_q; struct futex_hash_bucket *futex_bucket; struct list_head *list;
#ifdef CONFIG_X86
	struct fpu *fpu; struct fpstate *fpstate; struct fxregs_state *fxregs; struct pcpu_hot *hot;
#endif
};
struct cold_read_types cold_read_types;
