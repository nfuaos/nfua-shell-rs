/* SPDX-License-Identifier: GPL-2.0 */
/*
 * App Guard: the layout shared by the BPF programs (nfua_fw.bpf.c) and the helper
 * (src/services/appguard/abi.rs). Every `#define FW...` line here is turned into a Rust
 * constant by build.rs, and every struct carries a size check on both sides, so the two
 * can never drift apart silently.
 *
 * Plain integers only: one `#define NAME VALUE` per line, VALUE decimal or 0x hex.
 */
#ifndef NFUA_FW_ABI_H
#define NFUA_FW_ABI_H

/* fw_app.flags */
#define FWA_BLOCK_ALL 0x01 /* no internet for this app (loopback stays open unless FWA_LOOPBACK) */
#define FWA_ALLOW_ALL 0x02 /* explicit allow (beats deny-by-default) */
#define FWA_NET_RULES 0x04 /* has host/port rules */
#define FWA_LOOPBACK 0x08  /* also enforce on loopback (red warning in the window) */
#define FWA_ALERT 0x10     /* wake the notifier on a denial (rate limited to 1/s per app) */
#define FWA_NO_MPTCP 0x20  /* deny IPPROTO_MPTCP: kernel-made subflows cannot be hooked */
#define FWA_INHERIT 0x40   /* the identity survives exec of children */
#define FWA_UDP_RULES 0x80 /* some host/port rule can match UDP */

/* fw_cfg.mode */
#define FWM_ALLOW 0
#define FWM_DENY 1

/* fw_cfg.flags (FWC_MONITOR and FWC_ATTRIB may also come from the runtime word) */
#define FWC_HARDENED 0x01 /* identity comes from the exec stamp, copied on fork */
#define FWC_ATTRIB 0x02   /* record the owner of every internet socket (live view) */
#define FWC_HAS_CG 0x04   /* fw_cg_* has entries: walk cgroup ancestors */
#define FWC_HAS_UID 0x08  /* fw_uid_* has entries */
#define FWC_MONITOR 0x10  /* a live view is open: wake the ring buffer reader */
#define FWC_ALERTS 0x20   /* the notifier is running */

/*
 * fw_live (BPF_F_MMAPABLE array of u64, written by the helper with single 64-bit stores):
 * FW_LIVE_WORD = generation << 1 | half (0 = nothing published), FW_LIVE_RT = runtime FWC_* bits
 * that are not part of a ruleset (a live view is open).
 */
#define FW_LIVE_WORD 0
#define FW_LIVE_RT 1
#define FW_LIVE_SLOTS 2
#define FW_LIVE_HALF 0x1

/* Identity slots of one decision: own program, inherited launcher, the other file of the exec */
#define FW_SUBJ_OWN 0
#define FW_SUBJ_INHERIT 1
#define FW_SUBJ_ALT 2
#define FW_SUBJ_SLOTS 3

/* fw_rule.action */
#define FWR_ALLOW 1
#define FWR_DENY 2

/* fw_rule.family (0 = both) */
#define FWF_ANY 0
#define FWF_V4 4
#define FWF_V6 6

/* fw_rule.proto (0 = any) */
#define FWP_ANY 0
#define FWP_TCP 6
#define FWP_UDP 17

/* fw_event.hook */
#define FWH_CREATE 1
#define FWH_CONNECT 2
#define FWH_SENDMSG 3

/* fw_event.reason */
#define FWE_APP_BLOCK 1 /* the app is blocked */
#define FWE_RULE 2      /* a host/port rule of the app said deny */
#define FWE_DEFAULT 3   /* deny-by-default and nothing allowed it */
#define FWE_MPTCP 4     /* MPTCP refused so the app falls back to TCP */
#define FWE_RAW 5       /* raw or ping socket of an app with a block or host rule */

/* fw_sk.verdict */
#define FWV_DEFAULT 0
#define FWV_ALLOW 1
#define FWV_BLOCK 2

/* fw_stats slots (PERCPU_ARRAY) */
#define FWS_DENY_CREATE 0
#define FWS_DENY_CONNECT 1
#define FWS_DENY_SENDMSG 2
#define FWS_EV_DROP 3
#define FWS_IDENT_FAIL 4
#define FWS_STAMPS 5
#define FWS_SLOTS 8

/* Sizes */
#define FW_MAX_RULES 64
#define FW_MAX_APPS 8192
#define FW_MAX_RULESETS 2048
#define FW_MAX_CGROUPS 1024
#define FW_MAX_UIDS 256
#define FW_MAX_HITS 4096
#define FW_RINGBUF_BYTES 262144
#define FW_CG_DEPTH 8

#define FW_SIZEOF_IDENT 24
#define FW_SIZEOF_APP 8
#define FW_SIZEOF_RULE 24
#define FW_SIZEOF_RULES 1544
#define FW_SIZEOF_CFG 16
#define FW_SIZEOF_SK 64
#define FW_SIZEOF_STAMP 88
#define FW_SIZEOF_EVENT 80
#define FW_SIZEOF_HIT 16
#define FW_SIZEOF_ITER_REC 32

/* Layout version of fw_stamp: stamps move to a new build of the object only when it matches */
#define FW_STAMP_ABI 2

/* Tag of every identity-iterator record */
#define FW_ITER_MAGIC 0x4e46554149444e54
/* Tag of every exe-iterator record (`fd` holds the process id) */
#define FW_EXE_MAGIC 0x4e46554145584531

#ifdef __bpf__

/* Executable identity: the superblock device, inode and generation the hooks read. */
struct fw_ident {
	__u64 dev;
	__u64 ino;
	__u32 gen;
	__u32 _pad;
};

struct fw_app {
	__u32 app_id;
	__u32 flags;
};

/* addr holds 4 bytes for IPv4, 16 for IPv6, network order; ports are host order. */
struct fw_rule {
	__u8 family;
	__u8 proto;
	__u8 action;
	__u8 prefix;
	__u16 port_lo;
	__u16 port_hi;
	__u8 addr[16];
};

/* Most specific first; the first match decides. */
struct fw_rules {
	__u32 n;
	__u32 _pad;
	struct fw_rule r[FW_MAX_RULES];
};

/*
 * One per half (index = half). Written only while its half is inactive and no program can still
 * be reading it; the fw_live word then switches to it in one store.
 */
struct fw_cfg {
	__u32 mode;
	__u32 flags;
	__u64 generation;
};

/*
 * Per-socket owner and the cached apps of its creator (dumped by the live view through
 * sock_diag). The cache is only used while the creator itself, still running the same program,
 * acts on the socket and the fw_live word is the one it was made for.
 */
struct fw_sk {
	__u32 tgid;
	__u32 uid;
	__u32 app_id;   /* own app (FW_SUBJ_OWN) */
	__u8 verdict;
	__u8 aflags;    /* own app flags */
	__u8 iflags;    /* inherited launcher app flags */
	__u8 xflags;    /* flags of the other file of the exec (deny only, never FWA_ALLOW_ALL) */
	__u64 dev;
	__u64 ino;
	__u64 start_ns; /* start of the owning process (boot clock) */
	__u32 igen;
	__u32 iapp;     /* inherited launcher app */
	__u64 word;     /* the fw_live word the cached apps belong to */
	__u32 xapp;     /* app of the other file of the exec */
	__u32 exec_id;  /* low bits of the creator's self_exec_id: an exec ends the cache */
};

/*
 * Identity stamped at exec, kept on the thread-group leader. `exec_id` is the leader's
 * self_exec_id when the stamp was made: an exec the hooks did not see makes the stamp stale.
 * `inh_*` is the launcher an "exe+children" rule follows; it survives exec and fork.
 */
struct fw_stamp {
	__u64 dev;
	__u64 ino;
	__u32 gen;
	__u32 inh_gen;
	__u64 inh_dev;
	__u64 inh_ino;
	__u64 exec_id;
	__u64 pend_dev;
	__u64 pend_ino;
	__u32 pend_gen;
	__u32 pinh_gen;
	__u64 pinh_dev;
	__u64 pinh_ino;
};

struct fw_event {
	__u64 ts;
	__u32 tgid;
	__u32 uid;
	__u32 app_id;
	__u8 family;
	__u8 proto;
	__u8 hook;
	__u8 reason;
	__u16 dport;
	__u16 _pad;
	__u8 daddr[16];
	__u32 _pad2;
	__u64 dev;
	__u64 ino;
	char comm[16];
};

struct fw_hit {
	__u64 count;
	__u64 last_ns;
};

/* One record of the identity iterator: an open file of the helper itself (FW_ITER_MAGIC), or
 * the executable of one process (FW_EXE_MAGIC, `fd` = process id). */
struct fw_iter_rec {
	__u32 fd;
	__u32 gen;
	__u64 dev;
	__u64 ino;
	__u64 magic;
};

_Static_assert(sizeof(struct fw_ident) == FW_SIZEOF_IDENT, "fw_ident");
_Static_assert(sizeof(struct fw_app) == FW_SIZEOF_APP, "fw_app");
_Static_assert(sizeof(struct fw_rule) == FW_SIZEOF_RULE, "fw_rule");
_Static_assert(sizeof(struct fw_rules) == FW_SIZEOF_RULES, "fw_rules");
_Static_assert(sizeof(struct fw_cfg) == FW_SIZEOF_CFG, "fw_cfg");
_Static_assert(sizeof(struct fw_sk) == FW_SIZEOF_SK, "fw_sk");
_Static_assert(sizeof(struct fw_stamp) == FW_SIZEOF_STAMP, "fw_stamp");
_Static_assert(sizeof(struct fw_event) == FW_SIZEOF_EVENT, "fw_event");
_Static_assert(sizeof(struct fw_hit) == FW_SIZEOF_HIT, "fw_hit");
_Static_assert(sizeof(struct fw_iter_rec) == FW_SIZEOF_ITER_REC, "fw_iter_rec");
_Static_assert(__builtin_offsetof(struct fw_event, dev) == 48, "fw_event.dev");
_Static_assert(__builtin_offsetof(struct fw_sk, dev) == 16, "fw_sk.dev");
_Static_assert(__builtin_offsetof(struct fw_sk, word) == 48, "fw_sk.word");
_Static_assert(__builtin_offsetof(struct fw_rule, addr) == 8, "fw_rule.addr");

#endif /* __bpf__ */

#endif /* NFUA_FW_ABI_H */
