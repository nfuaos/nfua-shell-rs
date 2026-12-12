// SPDX-License-Identifier: GPL-2.0
/*
 * App Guard: per-app outbound rules enforced at socket(), connect() and unconnected sendto().
 *
 * Connected TCP/UDP traffic never runs a single instruction of this file: the socket hooks
 * fire once per call, never per packet.
 *
 * Who is asking: up to three identities, each looked up in the active ruleset.
 *  - own: the executable the process started from, stamped at exec (immune to PR_SET_MM exe
 *    swaps), or mm->exe_file when hardened identity is off or no valid stamp exists. Rules by
 *    service (cgroup) and by user apply when the executable has none.
 *  - inherited: the launcher of an "exe+children" rule, carried across exec and fork.
 *  - alt: the other file of the exec, when it differs from `own` (the interpreter behind a
 *    `#!` script with hardened identity, the script itself without). It can only ever deny, so
 *    a spoofed exe link never earns an allow.
 * Any identity that denies wins; otherwise an allow of `own` or `inherited` beats the default.
 *
 * Every map and link is pinned under /sys/fs/bpf/nfua-fw/, so enforcement continues after the
 * helper exits. A ruleset is published by one 64-bit store into fw_live (generation and half);
 * each decision reads that word once and uses only the half it names.
 */
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wmissing-declarations"
#include "vmlinux.h"
#pragma clang diagnostic pop
#include "nfua_bpf_defs.h"
#include "nfua_fw_abi.h"

char _license[] SEC("license") = "GPL";

#define AF_INET 2
#define AF_INET6 10
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define IPPROTO_IP 0
#define IPPROTO_TCP 6
#define IPPROTO_UDP 17
#define IPPROTO_MPTCP 262
#define BPF_F_MMAPABLE (1U << 10)

#define ALLOW 1
#define DENY 0

#define __array(name, val) typeof(val) *name[]
#define __noinline __attribute__((noinline))

/*
 * Keep a loaded value in a register of its own branch. Without it clang may sink loads of the
 * same field from a map value and from a kernel pointer into one shared instruction, which the
 * verifier refuses ("same insn cannot be used with different pointers").
 */
#define barrier_var(var) asm volatile("" : "+r"(var))

static struct task_struct *(* const bpf_get_current_task_btf)(void) = (void *)158;
static void *(* const bpf_sk_storage_get)(void *map, void *sk, void *value, __u64 flags) = (void *)107;
static __u64 (* const bpf_get_current_uid_gid)(void) = (void *)15;
static long (* const bpf_get_current_comm)(void *buf, __u32 size_of_buf) = (void *)16;
static long (* const bpf_seq_write)(struct seq_file *m, const void *data, __u32 len) = (void *)127;
static __u64 (* const bpf_get_current_ancestor_cgroup_id)(int ancestor_level) = (void *)123;

/* ---------------------------------------------------------------------------------------- */
/* Maps                                                                                     */
/* ---------------------------------------------------------------------------------------- */

/* The published word and the runtime bits; the helper mmaps this and stores whole words. */
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, FW_LIVE_SLOTS);
	__uint(map_flags, BPF_F_MMAPABLE);
	__type(key, __u32);
	__type(value, __u64);
} fw_live SEC(".maps");

/* Mode, flags and generation of each half. */
struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 2);
	__type(key, __u32);
	__type(value, struct fw_cfg);
} fw_cfg SEC(".maps");

/*
 * Never read by a program. Updating an element of a map-in-map makes the kernel wait until
 * every program that may still run with the old word has finished, so the helper can refill
 * the half that was just switched away from.
 */
struct fw_sync_inner_map {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, __u32);
	__type(value, __u32);
} fw_sync_inner SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY_OF_MAPS);
	__uint(max_entries, 1);
	__type(key, __u32);
	__array(values, struct fw_sync_inner_map);
} fw_sync SEC(".maps");

#define APPS_MAP(name)                                                                     \
	struct {                                                                           \
		__uint(type, BPF_MAP_TYPE_HASH);                                           \
		__uint(max_entries, FW_MAX_APPS);                                          \
		__type(key, struct fw_ident);                                              \
		__type(value, struct fw_app);                                              \
	} name SEC(".maps")

#define RULES_MAP(name)                                                                    \
	struct {                                                                           \
		__uint(type, BPF_MAP_TYPE_HASH);                                           \
		__uint(max_entries, FW_MAX_RULESETS);                                      \
		__type(key, __u32);                                                        \
		__type(value, struct fw_rules);                                            \
	} name SEC(".maps")

#define CG_MAP(name)                                                                       \
	struct {                                                                           \
		__uint(type, BPF_MAP_TYPE_HASH);                                           \
		__uint(max_entries, FW_MAX_CGROUPS);                                       \
		__type(key, __u64);                                                        \
		__type(value, struct fw_app);                                              \
	} name SEC(".maps")

#define UID_MAP(name)                                                                      \
	struct {                                                                           \
		__uint(type, BPF_MAP_TYPE_HASH);                                           \
		__uint(max_entries, FW_MAX_UIDS);                                          \
		__type(key, __u32);                                                        \
		__type(value, struct fw_app);                                              \
	} name SEC(".maps")

APPS_MAP(fw_apps_a);
APPS_MAP(fw_apps_b);
RULES_MAP(fw_rules_a);
RULES_MAP(fw_rules_b);
CG_MAP(fw_cg_a);
CG_MAP(fw_cg_b);
UID_MAP(fw_uid_a);
UID_MAP(fw_uid_b);

struct {
	__uint(type, BPF_MAP_TYPE_SK_STORAGE);
	__uint(map_flags, BPF_F_NO_PREALLOC);
	__type(key, int);
	__type(value, struct fw_sk);
} fw_sk SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_TASK_STORAGE);
	__uint(map_flags, BPF_F_NO_PREALLOC);
	__type(key, int);
	__type(value, struct fw_stamp);
} fw_stamp SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, FW_RINGBUF_BYTES);
} fw_events SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, FWS_SLOTS);
	__type(key, __u32);
	__type(value, __u64);
} fw_stats SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_LRU_PERCPU_HASH);
	__uint(max_entries, FW_MAX_HITS);
	__type(key, __u32);
	__type(value, struct fw_hit);
} fw_hits SEC(".maps");

/* ---------------------------------------------------------------------------------------- */
/* The published ruleset                                                                    */
/* ---------------------------------------------------------------------------------------- */

/* One consistent view for a whole decision: the word, its half and that half's settings. */
struct view {
	__u64 word;
	__u32 half;
	__u32 mode;
	__u32 flags; /* ruleset flags | runtime bits */
};

static __always_inline int view_get(struct view *v)
{
	__u32 k = FW_LIVE_WORD, r = FW_LIVE_RT;
	__u64 *w = bpf_map_lookup_elem(&fw_live, &k);
	__u64 *rt = bpf_map_lookup_elem(&fw_live, &r);
	struct fw_cfg *c;
	__u64 word, rtv;

	if (!w || !rt)
		return 0;
	word = *(volatile __u64 *)w;
	if (!word)
		return 0;
	rtv = *(volatile __u64 *)rt;
	k = (__u32)(word & FW_LIVE_HALF);
	c = bpf_map_lookup_elem(&fw_cfg, &k);
	if (!c)
		return 0;
	v->word = word;
	v->half = k;
	v->mode = c->mode;
	v->flags = c->flags | ((__u32)rtv & (FWC_MONITOR | FWC_ATTRIB));
	return 1;
}

static __always_inline void stat_add(__u32 slot)
{
	__u64 *v = bpf_map_lookup_elem(&fw_stats, &slot);
	if (v)
		*v += 1;
}

static __always_inline struct fw_app *app_by_ident(const struct view *v, const struct fw_ident *id)
{
	if (v->half)
		return bpf_map_lookup_elem(&fw_apps_b, id);
	return bpf_map_lookup_elem(&fw_apps_a, id);
}

static __always_inline struct fw_rules *rules_of(const struct view *v, __u32 app_id)
{
	if (v->half)
		return bpf_map_lookup_elem(&fw_rules_b, &app_id);
	return bpf_map_lookup_elem(&fw_rules_a, &app_id);
}

static __always_inline struct fw_app *app_by_cgroup(const struct view *v)
{
	struct fw_app *found = NULL;
	int level;

	/* Deepest match wins: a unit's own cgroup beats the slice above it. */
	for (level = 1; level <= FW_CG_DEPTH; level++) {
		__u64 id = bpf_get_current_ancestor_cgroup_id(level);
		struct fw_app *a;

		if (!id)
			break;
		if (v->half)
			a = bpf_map_lookup_elem(&fw_cg_b, &id);
		else
			a = bpf_map_lookup_elem(&fw_cg_a, &id);
		if (a)
			found = a;
	}
	return found;
}

static __always_inline struct fw_app *app_by_uid(const struct view *v, __u32 uid)
{
	if (v->half)
		return bpf_map_lookup_elem(&fw_uid_b, &uid);
	return bpf_map_lookup_elem(&fw_uid_a, &uid);
}

static __always_inline void set_ident(struct fw_ident *id, __u64 dev, __u64 ino, __u32 gen)
{
	barrier_var(dev);
	barrier_var(ino);
	barrier_var(gen);
	id->dev = dev;
	id->ino = ino;
	id->gen = gen;
	id->_pad = 0;
}

static __always_inline void ident_of_inode(struct inode *inode, struct fw_ident *id)
{
	set_ident(id, inode->i_sb->s_dev, inode->i_ino, inode->i_generation);
}

static __always_inline int same_ident(const struct fw_ident *a, const struct fw_ident *b)
{
	return a->dev == b->dev && a->ino == b->ino && a->gen == b->gen;
}

/* The stamp of a thread group, if it belongs to the program the leader runs now. */
static __always_inline struct fw_stamp *stamp_of(struct task_struct *leader, int *valid)
{
	struct fw_stamp *st = bpf_task_storage_get(&fw_stamp, leader, NULL, 0);
	__u64 now = leader->self_exec_id;

	*valid = st && st->ino && st->exec_id == now;
	return st;
}

/* ---------------------------------------------------------------------------------------- */
/* Who is asking                                                                            */
/* ---------------------------------------------------------------------------------------- */

struct subj {
	struct fw_ident id; /* the own identity: rules and attribution */
	__u32 uid;
	__u32 app[FW_SUBJ_SLOTS];
	__u32 fl[FW_SUBJ_SLOTS];
};

/*
 * The own identity (`id`) and the other file of the exec (`alt`, `*has_alt`).
 * 0 = a kernel thread (no mm): always allowed.
 */
static __always_inline int identities(const struct view *v, struct task_struct *task, struct fw_ident *id,
				      struct fw_ident *alt, int *has_alt, struct fw_stamp **stp)
{
	struct task_struct *leader = task->group_leader;
	struct mm_struct *mm = task->mm;
	struct fw_stamp *st;
	struct file *exe;
	int valid;

	*has_alt = 0;
	if (!mm)
		return 0;
	st = stamp_of(leader, &valid);
	*stp = st;
	exe = mm->exe_file;
	if ((v->flags & FWC_HARDENED) && valid) {
		set_ident(id, st->dev, st->ino, st->gen);
		if (exe) {
			ident_of_inode(exe->f_inode, alt);
			*has_alt = !same_ident(alt, id);
		}
		return 1;
	}
	if (!exe) {
		stat_add(FWS_IDENT_FAIL);
		return 0;
	}
	ident_of_inode(exe->f_inode, id);
	if (valid) {
		set_ident(alt, st->dev, st->ino, st->gen);
		*has_alt = !same_ident(alt, id);
	}
	return 1;
}

/* Own identity: exe, then cgroup ancestors (if service rules exist), then uid (if uid rules exist). */
static __always_inline struct fw_app *lookup_own(const struct view *v, const struct fw_ident *id, __u32 uid)
{
	struct fw_app *a = app_by_ident(v, id);

	if (a)
		return a;
	if (v->flags & FWC_HAS_CG) {
		a = app_by_cgroup(v);
		if (a)
			return a;
	}
	if (v->flags & FWC_HAS_UID)
		return app_by_uid(v, uid);
	return NULL;
}

static __always_inline int subject(const struct view *v, struct task_struct *task, struct subj *sj)
{
	struct fw_stamp *st = NULL;
	struct fw_ident alt, inh;
	struct fw_app *a;
	int has_alt;

	sj->app[0] = sj->app[1] = sj->app[2] = 0;
	sj->fl[0] = sj->fl[1] = sj->fl[2] = 0;
	if (!identities(v, task, &sj->id, &alt, &has_alt, &st))
		return 0;
	sj->uid = (__u32)bpf_get_current_uid_gid();

	a = lookup_own(v, &sj->id, sj->uid);
	if (a) {
		sj->app[FW_SUBJ_OWN] = a->app_id;
		sj->fl[FW_SUBJ_OWN] = a->flags;
	}
	if (st && st->inh_ino) {
		set_ident(&inh, st->inh_dev, st->inh_ino, st->inh_gen);
		a = app_by_ident(v, &inh);
		if (a && (a->flags & FWA_INHERIT)) {
			sj->app[FW_SUBJ_INHERIT] = a->app_id;
			sj->fl[FW_SUBJ_INHERIT] = a->flags;
		}
	}
	if (has_alt) {
		a = app_by_ident(v, &alt);
		if (a) {
			sj->app[FW_SUBJ_ALT] = a->app_id;
			sj->fl[FW_SUBJ_ALT] = a->flags & ~FWA_ALLOW_ALL;
		}
	}
	return 1;
}

/* ---------------------------------------------------------------------------------------- */
/* Events                                                                                   */
/* ---------------------------------------------------------------------------------------- */

static __always_inline void hit(__u32 app_id, __u64 now, int *wake)
{
	struct fw_hit *h = bpf_map_lookup_elem(&fw_hits, &app_id);

	if (!h) {
		struct fw_hit fresh = { .count = 1, .last_ns = now };
		bpf_map_update_elem(&fw_hits, &app_id, &fresh, BPF_ANY);
		return;
	}
	/* The notifier is woken at most once a second per app. */
	if (now - h->last_ns < 1000000000ULL)
		*wake = 0;
	h->count += 1;
	h->last_ns = now;
}

static __always_inline void deny_event(const struct view *v, const struct fw_ident *id, __u32 app_id,
				       __u32 aflags, __u8 family, __u8 proto, __u8 hook, __u8 reason,
				       __u16 dport, const __u8 *daddr)
{
	__u64 now = bpf_ktime_get_ns();
	int wake = (v->flags & FWC_MONITOR) || ((v->flags & FWC_ALERTS) && (aflags & FWA_ALERT));
	struct fw_event *e;
	int i;

	stat_add(hook == FWH_CREATE ? FWS_DENY_CREATE : hook == FWH_CONNECT ? FWS_DENY_CONNECT : FWS_DENY_SENDMSG);
	hit(app_id, now, &wake);
	if (v->flags & FWC_MONITOR)
		wake = 1;

	e = bpf_ringbuf_reserve(&fw_events, sizeof(*e), 0);
	if (!e) {
		stat_add(FWS_EV_DROP);
		return;
	}
	e->ts = now;
	e->tgid = bpf_get_current_pid_tgid() >> 32;
	e->uid = (__u32)bpf_get_current_uid_gid();
	e->app_id = app_id;
	e->family = family;
	e->proto = proto;
	e->hook = hook;
	e->reason = reason;
	e->dport = dport;
	e->_pad = 0;
	e->_pad2 = 0;
	for (i = 0; i < 16; i++)
		e->daddr[i] = daddr ? daddr[i] : 0;
	e->dev = id->dev;
	e->ino = id->ino;
	bpf_get_current_comm(e->comm, sizeof(e->comm));
	bpf_ringbuf_submit(e, wake ? 0 : BPF_RB_NO_WAKEUP);
}

/* ---------------------------------------------------------------------------------------- */
/* Address rules                                                                            */
/* ---------------------------------------------------------------------------------------- */

static __always_inline __u16 bswap16(__u16 v)
{
	return __builtin_bswap16(v);
}

static __always_inline __u32 bswap32(__u32 v)
{
	return __builtin_bswap32(v);
}

/* Does `addr` (network order bytes, 4 or 16 long) fall in the rule's prefix? */
static __always_inline int prefix_match(const struct fw_rule *r, const __u8 *addr, int len)
{
	int bits = r->prefix;
	int i;

	if (bits > len * 8)
		bits = len * 8;
	for (i = 0; i < 16; i++) {
		__u8 mask;

		if (i >= len || bits <= 0)
			break;
		mask = bits >= 8 ? 0xff : (__u8)(0xff << (8 - bits));
		if ((addr[i] & mask) != (r->addr[i] & mask))
			return 0;
		bits -= 8;
	}
	return 1;
}

static __always_inline int is_loopback(int fam, const __u8 *a)
{
	int i;

	if (fam == FWF_V4)
		return a[0] == 127 || (a[0] == 0 && a[1] == 0 && a[2] == 0 && a[3] == 0);
	for (i = 0; i < 15; i++)
		if (a[i])
			return 0;
	return a[15] == 1 || a[15] == 0;
}

/* One connect()/sendto() destination, and the reason of a denial once one is found. */
struct dest {
	__u8 addr[16]; /* network order; 4 bytes used for IPv4 */
	__u16 port;
	__u8 fam;
	__u8 proto;
	__u8 loopback;
	__u8 why;
	__u16 _pad;
};

/*
 * Host/port rules of one app; the first match decides. Returns FWR_ALLOW, FWR_DENY or 0 when
 * no rule matched. A global function: the verifier checks it once, not once per identity slot
 * of every caller.
 */
__noinline int fw_match_rules(const struct fw_rules *rs, const struct dest *d)
{
	int len, fam;
	__u32 n, i;

	if (!rs || !d)
		return 0;
	fam = d->fam;
	len = fam == FWF_V4 ? 4 : 16;
	n = rs->n;
	if (n > FW_MAX_RULES)
		n = FW_MAX_RULES;
	for (i = 0; i < FW_MAX_RULES; i++) {
		const struct fw_rule *r;

		if (i >= n)
			break;
		r = &rs->r[i];
		if (r->family && r->family != fam)
			continue;
		if (r->proto && r->proto != d->proto)
			continue;
		if (r->port_hi && (d->port < r->port_lo || d->port > r->port_hi))
			continue;
		if (r->prefix && !prefix_match(r, d->addr, len))
			continue;
		return r->action;
	}
	return 0;
}

/* The verdict of one identity slot for one destination: FWR_ALLOW, FWR_DENY or 0 (no opinion). */
static __always_inline int slot_verdict(const struct view *v, __u32 app_id, __u32 f, struct dest *d)
{
	int r = 0;

	if (!app_id || (d->loopback && !(f & FWA_LOOPBACK)))
		return 0;
	if (f & FWA_NET_RULES) {
		struct fw_rules *rs = rules_of(v, app_id);
		if (rs)
			r = fw_match_rules(rs, d);
	}
	if (r) {
		d->why = FWE_RULE;
		return r;
	}
	if (f & FWA_ALLOW_ALL)
		return FWR_ALLOW;
	if (f & FWA_BLOCK_ALL) {
		d->why = FWE_APP_BLOCK;
		return FWR_DENY;
	}
	return 0;
}

/* ---------------------------------------------------------------------------------------- */
/* Exec stamping                                                                            */
/* ---------------------------------------------------------------------------------------- */

/*
 * The outermost file of an exec (a shebang script, an AppImage) is seen first. This runs before
 * the exec can no longer fail and while the old thread-group leader still exists, so what the
 * new program inherits is worked out here and only made final at bprm_committed_creds.
 */
SEC("lsm/bprm_check_security")
int NFUA_BPF_PROG(fw_exec_check, struct linux_binprm *bprm, int ret)
{
	struct task_struct *task = bpf_get_current_task_btf();
	struct fw_stamp *st, *lst = NULL;
	struct fw_ident id, inh = {};
	struct view v;
	int lvalid;

	(void)ctx;
	if (ret)
		return ret;
	/* Only the first round: a script interpreter swaps `interp` away from `filename`. */
	if (bprm->interp != bprm->filename || !bprm->file)
		return 0;
	st = bpf_task_storage_get(&fw_stamp, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (!st)
		return 0;
	lst = stamp_of(task->group_leader, &lvalid);
	if (lst && lst->inh_ino)
		set_ident(&inh, lst->inh_dev, lst->inh_ino, lst->inh_gen);

	/* "exe+children": a launcher that is still followed keeps its children; otherwise this
	 * process becomes the launcher when its own rule says so. */
	if (view_get(&v)) {
		struct fw_app *a = inh.ino ? app_by_ident(&v, &inh) : NULL;

		if (!a || !(a->flags & FWA_INHERIT)) {
			struct fw_stamp *unused = NULL;
			struct fw_ident own, alt;
			int has_alt;

			if (identities(&v, task, &own, &alt, &has_alt, &unused)) {
				a = app_by_ident(&v, &own);
				if (a && (a->flags & FWA_INHERIT))
					inh = own;
			}
		}
	}
	st->pinh_dev = inh.dev;
	st->pinh_ino = inh.ino;
	st->pinh_gen = inh.gen;

	ident_of_inode(bprm->file->f_inode, &id);
	st->pend_dev = id.dev;
	st->pend_gen = id.gen;
	st->pend_ino = id.ino;
	return 0;
}

SEC("lsm/bprm_committed_creds")
int NFUA_BPF_PROG(fw_exec, struct linux_binprm *bprm)
{
	struct task_struct *task = bpf_get_current_task_btf();
	struct fw_stamp *st;
	struct fw_ident id;

	(void)ctx;
	/* After de_thread: `task` leads its thread group now. */
	st = bpf_task_storage_get(&fw_stamp, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (!st)
		return 0;
	if (st->pend_ino) {
		__u64 pdev = st->pend_dev, pino = st->pend_ino, idev = st->pinh_dev, iino = st->pinh_ino;
		__u32 pgen = st->pend_gen, igen = st->pinh_gen;

		barrier_var(pdev);
		barrier_var(pino);
		barrier_var(pgen);
		barrier_var(idev);
		barrier_var(iino);
		barrier_var(igen);
		st->dev = pdev;
		st->ino = pino;
		st->gen = pgen;
		st->inh_dev = idev;
		st->inh_ino = iino;
		st->inh_gen = igen;
	} else if (bprm->file) {
		ident_of_inode(bprm->file->f_inode, &id);
		st->dev = id.dev;
		st->ino = id.ino;
		st->gen = id.gen;
	}
	st->exec_id = task->self_exec_id;
	st->pend_dev = 0;
	st->pend_ino = 0;
	st->pend_gen = 0;
	st->pinh_dev = 0;
	st->pinh_ino = 0;
	st->pinh_gen = 0;
	stat_add(FWS_STAMPS);
	return 0;
}

/* A forked child carries the stamp and the inherited launcher of its parent. */
SEC("tp_btf/sched_process_fork")
int NFUA_BPF_PROG(fw_fork, struct task_struct *parent, struct task_struct *child)
{
	struct fw_stamp *ps, *cs;
	int valid;

	(void)ctx;
	if (child->pid != child->tgid)
		return 0; /* a thread: the leader's stamp is used */
	ps = stamp_of(parent->group_leader, &valid);
	if (!ps || (!valid && !ps->inh_ino))
		return 0;
	cs = bpf_task_storage_get(&fw_stamp, child, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
	if (!cs)
		return 0;
	if (valid) {
		cs->dev = ps->dev;
		cs->ino = ps->ino;
		cs->gen = ps->gen;
		cs->exec_id = child->self_exec_id;
	} else {
		cs->ino = 0;
	}
	cs->inh_dev = ps->inh_dev;
	cs->inh_ino = ps->inh_ino;
	cs->inh_gen = ps->inh_gen;
	return 0;
}

/* ---------------------------------------------------------------------------------------- */
/* Socket hooks                                                                             */
/* ---------------------------------------------------------------------------------------- */

static __always_inline void cache_apps(struct fw_sk *s, const struct view *v, const struct subj *sj)
{
	s->app_id = sj->app[FW_SUBJ_OWN];
	s->aflags = (__u8)sj->fl[FW_SUBJ_OWN];
	s->iapp = sj->app[FW_SUBJ_INHERIT];
	s->iflags = (__u8)sj->fl[FW_SUBJ_INHERIT];
	s->xapp = sj->app[FW_SUBJ_ALT];
	s->xflags = (__u8)sj->fl[FW_SUBJ_ALT];
	s->word = v->word;
}

static __always_inline void fill_sk(struct fw_sk *s, const struct view *v, struct task_struct *task,
				    const struct subj *sj, __u8 verdict)
{
	s->tgid = bpf_get_current_pid_tgid() >> 32;
	s->uid = sj->uid;
	s->verdict = verdict;
	s->dev = sj->id.dev;
	s->ino = sj->id.ino;
	s->igen = sj->id.gen;
	s->start_ns = task->group_leader->start_boottime;
	s->exec_id = (__u32)task->group_leader->self_exec_id;
	cache_apps(s, v, sj);
}

SEC("cgroup/sock_create")
int fw_sock_create(struct bpf_sock *ctx)
{
	struct task_struct *task;
	struct subj sj;
	struct view v;
	__u32 family = ctx->family, proto = ctx->protocol, type = ctx->type;
	__u32 any, k;
	__u8 fam;
	int ordinary;

	if (family != AF_INET && family != AF_INET6)
		return ALLOW;
	if (!view_get(&v))
		return ALLOW;
	task = bpf_get_current_task_btf();
	if (!subject(&v, task, &sj))
		return ALLOW;
	any = sj.fl[0] | sj.fl[1] | sj.fl[2];
	fam = family == AF_INET ? FWF_V4 : FWF_V6;
	ordinary = (type == SOCK_STREAM && (proto == IPPROTO_TCP || proto == IPPROTO_IP || proto == IPPROTO_MPTCP)) ||
		   (type == SOCK_DGRAM && (proto == IPPROTO_UDP || proto == IPPROTO_IP));

#pragma unroll
	for (k = 0; k < FW_SUBJ_SLOTS; k++) {
		__u32 f = sj.fl[k];

		if (!sj.app[k])
			continue;
		/* Blocked including this PC, no host exceptions: refused right here. */
		if ((f & FWA_BLOCK_ALL) && (f & FWA_LOOPBACK) && !(f & FWA_NET_RULES)) {
			deny_event(&v, &sj.id, sj.app[k], f, fam, (__u8)proto, FWH_CREATE, FWE_APP_BLOCK, 0, NULL);
			return DENY;
		}
		/* Raw and ping sockets are never seen by the address hooks: an app with a block or
		 * a host rule cannot have them (an ICMP tunnel would pass every host rule). */
		if (!ordinary && (f & (FWA_BLOCK_ALL | FWA_NET_RULES))) {
			deny_event(&v, &sj.id, sj.app[k], f, fam, (__u8)proto, FWH_CREATE, FWE_RAW, 0, NULL);
			return DENY;
		}
		if (proto == IPPROTO_MPTCP && (f & FWA_NO_MPTCP)) {
			deny_event(&v, &sj.id, sj.app[k], f, fam, IPPROTO_TCP, FWH_CREATE, FWE_MPTCP, 0, NULL);
			return DENY;
		}
	}
	if (v.mode == FWM_DENY && !ordinary && !((sj.fl[FW_SUBJ_OWN] | sj.fl[FW_SUBJ_INHERIT]) & FWA_ALLOW_ALL)) {
		deny_event(&v, &sj.id, sj.app[FW_SUBJ_OWN], sj.fl[FW_SUBJ_OWN], fam, (__u8)proto, FWH_CREATE, FWE_DEFAULT, 0,
			   NULL);
		return DENY;
	}
	if ((v.flags & FWC_ATTRIB) || any || v.mode == FWM_DENY) {
		struct fw_sk *s = bpf_sk_storage_get(&fw_sk, ctx, NULL, BPF_SK_STORAGE_GET_F_CREATE);
		if (s)
			fill_sk(s, &v, task, &sj,
				(sj.fl[0] & FWA_ALLOW_ALL) ? FWV_ALLOW : (any & FWA_BLOCK_ALL) ? FWV_BLOCK : FWV_DEFAULT);
	}
	return ALLOW;
}

/*
 * The shared decision of connect4/6 and sendmsg4/6. `d` holds the destination.
 */
static __always_inline int decide(struct bpf_sock_addr *ctx, struct dest *d, __u8 hook)
{
	struct task_struct *task = bpf_get_current_task_btf();
	struct bpf_sock *sk = ctx->sk;
	struct fw_sk *s;
	struct subj sj;
	struct view v;
	__u32 any, tgid, k;
	int granted = 0, mine;

	if (!sk || !view_get(&v))
		return ALLOW;
	d->proto = ctx->type == SOCK_STREAM ? FWP_TCP : FWP_UDP;
	d->why = FWE_DEFAULT;
	tgid = bpf_get_current_pid_tgid() >> 32;

	s = bpf_sk_storage_get(&fw_sk, sk, NULL, 0);
	/* The creator, still running the program it created the socket with (a socket kept
	 * across exec belongs to whatever runs now). */
	mine = s && s->tgid == tgid && s->start_ns == task->group_leader->start_boottime &&
	       s->exec_id == (__u32)task->group_leader->self_exec_id;
	if (mine && s->word == v.word) {
		/* Cached for this ruleset and this process: the common fast exit. */
		set_ident(&sj.id, s->dev, s->ino, s->igen);
		sj.uid = s->uid;
		sj.app[FW_SUBJ_OWN] = s->app_id;
		sj.fl[FW_SUBJ_OWN] = s->aflags;
		sj.app[FW_SUBJ_INHERIT] = s->iapp;
		sj.fl[FW_SUBJ_INHERIT] = s->iflags;
		sj.app[FW_SUBJ_ALT] = s->xapp;
		sj.fl[FW_SUBJ_ALT] = s->xflags;
	} else {
		/* A new ruleset, another process using a socket it was handed, or the creator after
		 * an exec: the process that acts now is judged, all of it from now (never the
		 * creator's uid or file with the caller's cgroup). Only the creator's own record is
		 * refreshed. */
		if (!subject(&v, task, &sj))
			return ALLOW;
		any = sj.fl[0] | sj.fl[1] | sj.fl[2];
		if (!s && ((v.flags & FWC_ATTRIB) || any || v.mode == FWM_DENY)) {
			s = bpf_sk_storage_get(&fw_sk, sk, NULL, BPF_SK_STORAGE_GET_F_CREATE);
			if (s && !s->tgid) {
				fill_sk(s, &v, task, &sj, FWV_DEFAULT);
				mine = 1;
			}
		} else if (mine) {
			cache_apps(s, &v, &sj);
		}
	}
	any = sj.fl[0] | sj.fl[1] | sj.fl[2];
	if (!(any & (FWA_NET_RULES | FWA_BLOCK_ALL)) && v.mode == FWM_ALLOW)
		return ALLOW;

	d->loopback = is_loopback(d->fam, d->addr);
	for (k = 0; k < FW_SUBJ_SLOTS; k++) {
		int r = slot_verdict(&v, sj.app[k], sj.fl[k], d);

		if (r == FWR_DENY) {
			if (s && mine)
				s->verdict = FWV_BLOCK;
			deny_event(&v, &sj.id, sj.app[k], sj.fl[k], d->fam, d->proto, hook, d->why, d->port, d->addr);
			return DENY;
		}
		/* The other file of the exec never allows. */
		if (r == FWR_ALLOW && k != FW_SUBJ_ALT)
			granted = 1;
	}
	if (granted) {
		if (s && mine)
			s->verdict = FWV_ALLOW;
		return ALLOW;
	}
	/* Loopback stays open unless a rule covers this PC too. */
	if (d->loopback && !(any & FWA_LOOPBACK))
		return ALLOW;
	if (v.mode == FWM_DENY) {
		if (s && mine)
			s->verdict = FWV_BLOCK;
		deny_event(&v, &sj.id, sj.app[FW_SUBJ_OWN], sj.fl[FW_SUBJ_OWN], d->fam, d->proto, hook, FWE_DEFAULT, d->port,
			   d->addr);
		return DENY;
	}
	return ALLOW;
}

static __always_inline int decide4(struct bpf_sock_addr *ctx, __u8 hook)
{
	struct dest d = {};
	__u32 ip = ctx->user_ip4;

	__builtin_memcpy(d.addr, &ip, 4);
	d.fam = FWF_V4;
	d.port = bswap16((__u16)ctx->user_port);
	return decide(ctx, &d, hook);
}

static __always_inline int decide6(struct bpf_sock_addr *ctx, __u8 hook)
{
	struct dest d = {};
	__u32 w0 = ctx->user_ip6[0], w1 = ctx->user_ip6[1], w2 = ctx->user_ip6[2], w3 = ctx->user_ip6[3];

	d.port = bswap16((__u16)ctx->user_port);
	/* ::ffff:a.b.c.d is an IPv4 destination on a dual-stack socket. */
	if (w0 == 0 && w1 == 0 && w2 == bswap32(0x0000ffff)) {
		__builtin_memcpy(d.addr, &w3, 4);
		d.fam = FWF_V4;
		return decide(ctx, &d, hook);
	}
	__builtin_memcpy(d.addr, &w0, 4);
	__builtin_memcpy(d.addr + 4, &w1, 4);
	__builtin_memcpy(d.addr + 8, &w2, 4);
	__builtin_memcpy(d.addr + 12, &w3, 4);
	d.fam = FWF_V6;
	return decide(ctx, &d, hook);
}

SEC("cgroup/connect4")
int fw_connect4(struct bpf_sock_addr *ctx)
{
	return decide4(ctx, FWH_CONNECT);
}

SEC("cgroup/connect6")
int fw_connect6(struct bpf_sock_addr *ctx)
{
	return decide6(ctx, FWH_CONNECT);
}

SEC("cgroup/sendmsg4")
int fw_sendmsg4(struct bpf_sock_addr *ctx)
{
	return decide4(ctx, FWH_SENDMSG);
}

SEC("cgroup/sendmsg6")
int fw_sendmsg6(struct bpf_sock_addr *ctx)
{
	return decide6(ctx, FWH_SENDMSG);
}

/* ---------------------------------------------------------------------------------------- */
/* Identity iterator: the exact keys the hooks read, for the open files of one task         */
/* ---------------------------------------------------------------------------------------- */

SEC("iter/task_file")
int fw_ident_iter(struct bpf_iter__task_file *ctx)
{
	struct seq_file *seq = ctx->meta->seq;
	struct task_struct *task = ctx->task;
	struct file *file = ctx->file;
	struct fw_iter_rec rec = {};

	if (!task || !file)
		return 0;
	rec.fd = ctx->fd;
	rec.dev = file->f_inode->i_sb->s_dev;
	rec.ino = file->f_inode->i_ino;
	rec.gen = file->f_inode->i_generation;
	rec.magic = FW_ITER_MAGIC;
	bpf_seq_write(seq, &rec, sizeof(rec));
	return 0;
}

/*
 * Exe iterator: the executable of every process, read from the kernel's own inode (no file is
 * opened, so a process can never make the reader wait on its files).
 */
SEC("iter/task")
int fw_exe_iter(struct bpf_iter__task *ctx)
{
	struct seq_file *seq = ctx->meta->seq;
	struct task_struct *task = ctx->task;
	struct fw_iter_rec rec = {};
	struct mm_struct *mm;
	struct file *exe;

	if (!task || task->pid != task->tgid)
		return 0;
	mm = task->mm;
	if (!mm)
		return 0;
	exe = mm->exe_file;
	if (!exe)
		return 0;
	rec.fd = task->tgid;
	rec.dev = exe->f_inode->i_sb->s_dev;
	rec.ino = exe->f_inode->i_ino;
	rec.gen = exe->f_inode->i_generation;
	rec.magic = FW_EXE_MAGIC;
	bpf_seq_write(seq, &rec, sizeof(rec));
	return 0;
}
