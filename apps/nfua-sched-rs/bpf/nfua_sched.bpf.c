/* SPDX-License-Identifier: GPL-2.0 */
/*
 * nfua_sched.bpf.c — NFUA OS native sched_ext eBPF scheduler (v7.0):
 *  - Cache-line isolated per-CPU state & 100us batched vtime (zero false sharing)
 *  - Per-CPU 1-in-16 anti-starvation rotation + pinned-affinity guards (bounded <150ms)
 *  - CO-RE relocatable flags (Linux 6.14/6.17 through 7.0+) + cpu_release RT safety
 *  - Dual-CCD L3 sanctuary + per-LLC throughput sharding (DSQ_LLC_0 / DSQ_LLC_1)
 *  - Hybrid P+E split queue (DSQ_INTER_DOMAIN) + capacity-scaled vtime + cpuperf boost
 *  - Zero-config in-BPF auto_game_tgid_map (dxvk/vkd3d/gamescope) + spoofing protection
 *  - Native idle_smtmask + SCX_WAKE_SYNC locality + zero duplicate enqueue idle scans
 *  - Class slices kept on empty dispatch (never the kernel's 20 ms default) and on re-enqueue
 *  - Per-task runnable-age floor + bounded 1-CPU local admission (no shared-DSQ starvation)
 *  - Targeted SCX_ENQ_PREEMPT for Audio/WM/render wakeups; 3 ms game-worker slice ceiling
 */

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wmissing-declarations"
#include "vmlinux.h"
#pragma clang diagnostic pop
#include "nfua_bpf_defs.h"

char _license[] SEC("license") = "GPL";

/* Not in the shared defs header: the firewall object declares its own. */
static struct task_struct *(* const bpf_get_current_task_btf)(void) = (void *)158;

#define NFUA_MAX_CPUS 256

/* Domain DSQs (contiguous 10..16 for O(1) anti-starvation rotation; permanent DSQ types!) */
#define DSQ_FAST_DOMAIN   10ULL /* PRIQ(vtime): FG VIP (Audio, WM, Game Main/Render) */
#define DSQ_INTER_DOMAIN  11ULL /* PRIQ(vtime): Hybrid P+E Interactive queue (safe E-core overflow) */
#define DSQ_SLOW_DOMAIN   12ULL /* PRIQ(vtime): Hybrid P+E Batch / Battery queue */
#define DSQ_BATCH_DOMAIN  13ULL /* PRIQ(vtime): Dual-CCD / Passive SMT Shield Batch queue */
#define DSQ_LLC_0         14ULL /* PRIQ(vtime): Per-LLC throughput shard 0 */
#define DSQ_LLC_1         15ULL /* PRIQ(vtime): Per-LLC throughput shard 1 */
#define DSQ_WORKER_FIFO   16ULL /* FIFO(strict): Dual-CCD strict X3D secondary game workers (never mixes vtime!) */
#define NFUA_NR_DSQS      7ULL

/* Task classification tiers */
#define CLASS_NONE        0
#define CLASS_AUDIO_RT    1
#define CLASS_SHELL_WM    2
#define CLASS_GAME_FG     3
#define CLASS_INTERACTIVE 4
#define CLASS_BATCH_BG    5

/* Scheduler modes */
#define MODE_BALANCED 0
#define MODE_ESPORTS  1
#define MODE_CREATOR  2
#define MODE_BATTERY  3

/* Anti-starvation & latch thresholds */
#define STARVE_BATCH_NS   150000000ULL /* 150 ms */
#define STARVE_SLOW_E_NS  120000000ULL /* 120 ms (E-core escape hatch) */
#define STARVE_SLOW_P_NS  250000000ULL /* 250 ms (P-core escape hatch if all E-cores offline) */
#define GAME_HOLD_NS      250000000ULL /* 250 ms inter-frame hysteresis latch */
#define AUTO_GAME_TTL_NS  5000000000ULL /* 5 s auto-game TGID lease */
#define VTIME_BATCH_NS    1000000ULL   /* 1 ms per-CPU vtime flush quantum (10x fewer cross-CCD atomics) */
#define CLASS_CACHE_NS    250000000ULL /* 250 ms per-task classification cache (0 map lookups on hot path) */
/* Per-task runnable-age floor: any task waiting this long in a shared DSQ is pulled by the next
 * CPU that may run it (or that CPU is kicked), whatever the queue policy says. Far below the
 * 15 s watchdog, far above normal fair-share waits. */
#define AGE_FG_NS         100000000ULL /* 100 ms for Audio/WM/Game/Interactive */
#define AGE_BATCH_NS      250000000ULL /* 250 ms for batch */
#define AGE_SCAN_NS        20000000ULL /* one rescue scan every 20 ms (one CPU at a time) */
#define AGE_SCAN_DEPTH    32           /* tasks inspected per DSQ per scan */
/* Consecutive 1-CPU local inserts a CPU accepts without running .dispatch while shared DSQs
 * hold work; past it, pinned tasks take the shared path so the CPU has to dispatch. */
#define LOCAL_BURST_MAX      32U
#define LOCAL_BURST_MAX_KTH 128U
/* Non-VIP game worker slice ceiling in every mode (packed X3D keeps 2.5 ms). */
#define WORKER_SLICE_MAX_NS  3000000ULL
#define WORKER_SLICE_PACK_NS 2500000ULL
/* Slice for an exiting task (SCX_OPS_ENQ_EXITING): enough to finish its teardown, never the
 * kernel's 20 ms SCX_SLICE_DFL. */
#define EXIT_SLICE_NS        1000000ULL
#define NFUA_PF_EXITING      0x00000004U
/* cpuperf boost hold after the last VIP ran on a CPU. */
#define PERF_BOOST_HOLD_NS  50000000ULL
#define PERF_UNKNOWN 0
#define PERF_BOOSTED 1
#define PERF_LOW     2
#define __arg_trusted     __attribute__((btf_decl_tag("arg:trusted")))

enum nfua_stat_idx {
    STAT_LOCAL_FAST = 0,
    STAT_AUDIO      = 1,
    STAT_SHELL_WM   = 2,
    STAT_GAME       = 3,
    STAT_INTER      = 4,
    STAT_BATCH      = 5,
    STAT_SPILL      = 6,
    STAT_PREEMPT    = 7,
    STAT_RESCUE     = 8, /* aged tasks pulled by the runnable-age floor */
    STAT_BUDGET     = 9, /* pinned inserts sent to the shared path by the local budget */
    STAT_MAX        = 10,
};

struct nfua_cpu_info {
    __u64 llc_mask;
    __u32 llc_id;
    __u32 is_fast;
    __u32 is_online;
    __u32 perf_cap;
    __s32 sibling_cpu; /* -1 if no SMT sibling */
    __u32 pad;
};

struct nfua_sched_cfg {
    __u64 fast_cpu_mask;
    __u64 slow_cpu_mask;
    __u64 ccd0_mask;           /* LLC 0 CPU mask (V-Cache CCD on X3D / CCD0 on dual-CCD) */
    __u64 ccd_other_mask;      /* LLC 1+ CPU mask */
    __u32 mode;
    __u32 nr_cpus;
    __u32 nr_fast_cpus;
    __u32 llc_count;
    __u32 has_asymmetric;
    __u32 has_smt;
    __u32 allow_batch_on_fast;
    __u32 game_elastic_spill;
    __u32 slice_audio_ns;
    __u32 slice_wm_ns;
    __u32 slice_game_ns;
    __u32 slice_inter_ns;
    __u32 slice_batch_ns;
    __u32 passive_smt_shield;
    __u32 ccd_game_isolate;    /* 0=off, 1=always CCD0, 2=dynamic on batch load */
    __u32 batch_weight;
    __u32 game_weight;
    __u32 game_demote_ms;      /* 0 -> default 40 ms */
    __u32 nr_ccd0_cpus;
    __u32 nr_online_cpus;      /* actual online CPU count (keeps vtime accurate under nosmt) */
    __u64 gpu_irq_mask;        /* CPUs handling high-rate GPU MSI/MSI-X IRQs (avoid for game threads) */
    __u64 prefcore_top_mask;   /* Top AMD prefcore / ITMT golden cores in LLC 0 (strict VIP first pick) */
};

/* Dedicated 64-byte cache line per CPU — zero cross-core false sharing! */
struct nfua_cpu_state {
    __u8  cur_class;
    __u8  perf_state;    /* PERF_UNKNOWN / PERF_BOOSTED / PERF_LOW */
    __u8  cur_is_worker;
    __u8  pad0;
    __u8  pad[4];
    __u64 last_kick_ns;
    __u64 fast_vtime_acc;
    __u64 slow_vtime_acc;
    __u32 disp_seq;
    __u32 local_burst;   /* 1-CPU local inserts since this CPU last ran .dispatch */
    __u64 boost_until_ns;
    __u64 pad3[2];
} __attribute__((aligned(64)));
_Static_assert(sizeof(struct nfua_cpu_state) == 64, "nfua_cpu_state must stay one cache line");

struct nfua_task_ctx {
    __u64 vtime;
    __u64 last_run_ns;
    __u64 burst_run_ns;
    __u64 ewma_run_ns;
    __u64 class_valid_until_ns;
    __u32 sleep_score;
    __u8  cached_class;
    __u8  cached_strict_vip;
    __u8  counted_fg;
    __u8  counted_batch;
    __u8  pad_t[4];
    __u64 enq_ns;        /* last insert into a shared DSQ (runnable-age floor) */
};

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, NFUA_MAX_CPUS);
    __type(key, __u32);
    __type(value, struct nfua_cpu_info);
} cpu_topo_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct nfua_sched_cfg);
} sched_cfg_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 4096);
    __type(key, __u32);
    __type(value, __u8);
} tgid_class_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 4096);
    __type(key, __u32);
    __type(value, __u8);
} tid_class_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 1024);
    __type(key, __u32);
    __type(value, __u64);
} auto_game_tgid_map SEC(".maps");

/* Why the kernel ejected the scheduler, pushed once from .exit: the daemon's poll() wakes the
 * moment it happens instead of finding /sys/kernel/sched_ext/state changed on its next tick.
 * Layout shared with `ExitEvent` in main.rs. */
#define NFUA_EXIT_REASON_LEN 128
#define NFUA_EXIT_MSG_LEN 256
struct nfua_exit_event {
    __s32 kind;
    __u32 pad;
    __s64 exit_code;
    char reason[NFUA_EXIT_REASON_LEN];
    char msg[NFUA_EXIT_MSG_LEN];
};

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 4096);
} exit_events SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_TASK_STORAGE);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    __type(key, int);
    __type(value, struct nfua_task_ctx);
} task_ctx_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
    __uint(max_entries, STAT_MAX);
    __type(key, __u32);
    __type(value, __u64);
} stats_map SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, NFUA_MAX_CPUS);
    __type(key, __u32);
    __type(value, struct nfua_cpu_state);
} cpu_state_map SEC(".maps");

/* Cache-line isolated hot globals (eliminates cross-CCD .bss false sharing!) */
static volatile __u64 fast_vtime __attribute__((aligned(64)));
static volatile __u64 slow_vtime __attribute__((aligned(64)));

struct nfua_game_state {
    volatile __s32 active_tasks;
    __u32 pad;
    volatile __u64 active_until_ns;
} __attribute__((aligned(64)));
static struct nfua_game_state g_game;

struct nfua_batch_state {
    volatile __s32 active_tasks;
    __u32 pad;
    volatile __u64 ccd_iso_hold_until_ns;
} __attribute__((aligned(64)));
static struct nfua_batch_state g_batch;

static volatile __s32 active_fg_cores __attribute__((aligned(64)));

struct nfua_drain_state {
    volatile __u64 batch_last_drain_ns;
    volatile __u64 slow_last_drain_ns;
} __attribute__((aligned(64)));
static struct nfua_drain_state g_drain;

struct nfua_age_state {
    volatile __u64 next_scan_ns;
} __attribute__((aligned(64)));
static struct nfua_age_state g_age;

static __always_inline __u64 read_vtime(const volatile __u64 *vp)
{
    return *vp;
}

static __always_inline void stat_inc(__u32 idx)
{
    __u64 *p = bpf_map_lookup_elem(&stats_map, &idx);
    if (p)
        (*p)++;
}

static __always_inline struct nfua_sched_cfg *get_cfg(void)
{
    __u32 zero = 0;
    return bpf_map_lookup_elem(&sched_cfg_map, &zero);
}

static __always_inline struct nfua_cpu_state *get_cpu_state(s32 cpu)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return NULL;
    __u32 idx = (__u32)cpu;
    return bpf_map_lookup_elem(&cpu_state_map, &idx);
}

static __always_inline bool cpu_in_mask(s32 cpu, __u64 mask)
{
    if (cpu < 0 || cpu >= 64)
        return false;
    return (mask & (1ULL << (__u32)cpu)) != 0;
}

static __always_inline bool is_fast_cpu(s32 cpu, const struct nfua_sched_cfg *cfg)
{
    if (!cfg || !cfg->has_asymmetric)
        return true;
    if (cpu >= 0 && cpu < 64)
        return cpu_in_mask(cpu, cfg->fast_cpu_mask);
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return true;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    return ci ? (ci->is_fast != 0) : true;
}

static __always_inline __u32 cpu_llc_id(s32 cpu)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return 0;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    return ci ? ci->llc_id : 0;
}

static __always_inline __u64 cpu_llc_mask(s32 cpu, __u64 fallback_mask)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return fallback_mask;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    return (ci && ci->llc_mask) ? ci->llc_mask : fallback_mask;
}

static __always_inline s32 cpu_sibling(s32 cpu)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return -1;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    if (!ci || ci->sibling_cpu < 0 || ci->sibling_cpu >= NFUA_MAX_CPUS)
        return -1;
    return ci->sibling_cpu;
}

static __always_inline __u32 cpu_perf_cap(s32 cpu)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return 1024;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    if (!ci || ci->perf_cap == 0)
        return 1024;
    if (ci->perf_cap < 256)
        return 256;
    if (ci->perf_cap > 1024)
        return 1024;
    return ci->perf_cap;
}

static __always_inline bool cpu_is_online_safe(s32 cpu)
{
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return false;
    const struct cpumask *online = scx_bpf_get_online_cpumask();
    bool ok = false;
    if (online) {
        ok = bpf_cpumask_test_cpu((__u32)cpu, online);
        scx_bpf_put_cpumask(online);
    }
    return ok;
}

__attribute__((noinline)) int task_has_online_in_mask(
    struct task_struct *p __arg_trusted,
    __u64 mask,
    s32 nr_cpus
)
{
    s32 limit = nr_cpus > 64 ? 64 : nr_cpus;
    if (!mask || limit <= 0)
        return 0;
    const struct cpumask *online = scx_bpf_get_online_cpumask();
    if (!online)
        return 0;
    struct bpf_iter_num it;
    int *vp;
    int found = 0;
    bpf_iter_num_new(&it, 0, limit);
    while ((vp = bpf_iter_num_next(&it))) {
        s32 i = *vp;
        if (i < 0 || i >= 64)
            break;
        if ((mask & (1ULL << (__u32)i)) &&
            bpf_cpumask_test_cpu((__u32)i, online) &&
            bpf_cpumask_test_cpu((__u32)i, p->cpus_ptr)) {
            found = 1;
            break;
        }
    }
    bpf_iter_num_destroy(&it);
    scx_bpf_put_cpumask(online);
    return found;
}

static __always_inline bool is_fg_tier(__u8 cls)
{
    return cls >= CLASS_AUDIO_RT && cls <= CLASS_GAME_FG;
}

static __always_inline void touch_game_latch(__u64 now)
{
    /* Debounced refresh: ~8 writes/sec instead of 100,000+ writes/sec! */
    __u64 until = g_game.active_until_ns;
    if (now + (GAME_HOLD_NS >> 1) > until)
        g_game.active_until_ns = now + GAME_HOLD_NS;
}

static __always_inline bool game_is_active(__u64 now)
{
    /* Zero global atomic reads/writes: purely debounced timestamp latch (~8 stores/sec). */
    __u64 until = g_game.active_until_ns;
    return until != 0 && now < until;
}

static __always_inline void note_batch_drain(__u64 now)
{
    if (now > g_drain.batch_last_drain_ns + 5000000ULL)
        g_drain.batch_last_drain_ns = now;
}

static __always_inline void note_slow_drain(__u64 now)
{
    if (now > g_drain.slow_last_drain_ns + 5000000ULL)
        g_drain.slow_last_drain_ns = now;
}

static __always_inline bool batch_dsq_starved(__u64 now)
{
    if (scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) <= 0)
        return false;
    __u64 last = g_drain.batch_last_drain_ns;
    return last != 0 && now > last + STARVE_BATCH_NS;
}

static __always_inline bool slow_dsq_starved(__u64 now, __u64 thresh_ns)
{
    if (scx_bpf_dsq_nr_queued(DSQ_SLOW_DOMAIN) <= 0)
        return false;
    __u64 last = g_drain.slow_last_drain_ns;
    return last != 0 && now > last + thresh_ns;
}

static __always_inline bool sibling_running_fg(s32 cpu)
{
    s32 sib = cpu_sibling(cpu);
    if (sib < 0)
        return false;
    struct nfua_cpu_state *st = get_cpu_state(sib);
    return st && is_fg_tier(st->cur_class);
}

static __always_inline bool passive_shield_active(const struct nfua_sched_cfg *cfg)
{
    if (!cfg || !cfg->has_smt || !cfg->passive_smt_shield)
        return false;
    __u32 phys = cfg->nr_online_cpus > 1 ? (cfg->nr_online_cpus >> 1) : 1;
    if (phys <= 2)
        return false;
    __s32 cur = active_fg_cores;
    return cur > 0 && (__u32)cur < (phys - 1);
}

static __always_inline bool batch_storm_latched(__u64 now)
{
    __s32 total_batch = g_batch.active_tasks + (__s32)scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN);
    if (total_batch >= 2)
        return true;
    __u64 hold = g_batch.ccd_iso_hold_until_ns;
    return hold != 0 && now < hold;
}

static __always_inline bool ccd_iso_capable(const struct nfua_sched_cfg *cfg)
{
    return cfg && !cfg->has_asymmetric && cfg->llc_count > 1 &&
           cfg->ccd_game_isolate && cfg->ccd0_mask && cfg->ccd_other_mask;
}

static __always_inline bool ccd_iso_for_class(const struct nfua_sched_cfg *cfg, __u8 cls, __u64 now)
{
    (void)cls;
    if (!ccd_iso_capable(cfg))
        return false;
    if (!game_is_active(now))
        return false;
    if (cfg->ccd_game_isolate == 1)
        return true;
    return batch_storm_latched(now);
}

static __always_inline bool comm_eq(const char *comm, const char *lit, __u32 len_with_nul)
{
    return bpf_strncmp(comm, len_with_nul, lit) == 0;
}

static __always_inline bool comm_prefix(const char *comm, const char *lit, __u32 prefix_len)
{
    return bpf_strncmp(comm, prefix_len, lit) == 0;
}

__attribute__((noinline)) int is_ccd0_strict_vip(struct task_struct *p __arg_trusted, __u8 cls)
{
    /* Audio is not glued to the game CCD: its RR data loops bypass sched_ext anyway, and the
     * TS main threads belong with the rest of the non-game work on the other CCD. */
    if (cls == CLASS_SHELL_WM)
        return 1;
    if (cls != CLASS_GAME_FG)
        return 0;
    /* Keep the game's TGID main thread and hot GPU render/submit threads strictly glued
     * to CCD0's single L3 cache (zero Infinity Fabric bouncing on CS2/Source 2/DX12),
     * while allowing secondary worker pools to elastically overflow to CCD1 on >8-core bursts. */
    if (p->pid == p->tgid)
        return 1;
    if (comm_prefix(p->comm, "VKRender", 8) ||
        comm_prefix(p->comm, "vkd3d_qu", 8) ||
        comm_prefix(p->comm, "vkd3d-sw", 8) ||
        comm_prefix(p->comm, "vkd3d_fe", 8) ||
        comm_prefix(p->comm, "dxvk-sub", 8) ||
        comm_prefix(p->comm, "dxvk-que", 8) ||
        comm_prefix(p->comm, "dxvk-cs", 7))
        return 1;
    return 0;
}

static __attribute__((noinline)) __u8 classify_task(
    struct task_struct *p,
    struct nfua_task_ctx *tctx,
    const struct nfua_sched_cfg *cfg,
    __u64 now
)
{
    /* 2-instruction hot-path classification cache: skips 2 hash map lookups +
     * ~20 bpf_strncmp calls on 99.9%+ of game wakeups! */
    if (tctx && tctx->cached_class >= CLASS_AUDIO_RT && tctx->cached_class <= CLASS_BATCH_BG &&
        now < tctx->class_valid_until_ns)
        return tctx->cached_class;

    __u64 demote_ns = (cfg && cfg->game_demote_ms)
        ? ((__u64)cfg->game_demote_ms * 1000000ULL)
        : 40000000ULL;
    bool game_active = game_is_active(now);
    bool hog = tctx && tctx->sleep_score == 0 &&
               tctx->ewma_run_ns > demote_ns &&
               tctx->burst_run_ns > demote_ns;

    /* 1. Explicit root-supplied live hints (TID overrides TGID; trusted PIDs never hog-demote off CCD0) */
    __u32 tid = (__u32)p->pid;
    __u8 *tid_hint = bpf_map_lookup_elem(&tid_class_map, &tid);
    if (tid_hint && *tid_hint >= CLASS_AUDIO_RT && *tid_hint <= CLASS_BATCH_BG)
        return *tid_hint;

    __u32 tgid = (__u32)p->tgid;
    __u8 *hint = bpf_map_lookup_elem(&tgid_class_map, &tgid);
    if (hint && *hint >= CLASS_AUDIO_RT && *hint <= CLASS_BATCH_BG)
        return *hint;

    /* 2. Built-in zero-config recognition (sustained hogs demote to prevent prctl spoofing!) */
    if (comm_eq(p->comm, "pipewire", 9) ||
        comm_eq(p->comm, "pipewire-pulse", 15) ||
        comm_eq(p->comm, "wireplumber", 12) ||
        comm_eq(p->comm, "pw-data-loop", 13) ||
        comm_eq(p->comm, "jackd", 6))
        return hog ? CLASS_INTERACTIVE : CLASS_AUDIO_RT;

    /* Xorg's input thread reads the mouse (8 kHz on this desk): VIP like Xorg itself. The thread
     * name alone is generic, so the process (group leader) must be Xorg too. */
    if (comm_eq(p->comm, "InputThread", 12)) {
        char leader[16] = {};
        struct task_struct *gl = p->group_leader;
        if (gl && bpf_probe_read_kernel(leader, sizeof(leader), &gl->comm) == 0 &&
            comm_eq(leader, "Xorg", 5))
            return hog ? CLASS_INTERACTIVE : CLASS_SHELL_WM;
    }

    if (comm_eq(p->comm, "nfua-wm", 8) ||
        comm_eq(p->comm, "Xorg", 5) ||
        comm_eq(p->comm, "Xwayland", 9) ||
        comm_eq(p->comm, "kwin_wayland", 13) ||
        comm_eq(p->comm, "Hyprland", 9) ||
        comm_eq(p->comm, "sway", 5) ||
        comm_eq(p->comm, "gnome-shell", 12) ||
        comm_eq(p->comm, "nfua-taskbar", 13) ||
        comm_eq(p->comm, "nfua-overlay", 13) ||
        comm_eq(p->comm, "nv_queue", 9) ||
        comm_prefix(p->comm, "nvidia", 6) ||
        comm_prefix(p->comm, "irq/", 4)) {
        bool is_kth = (p->flags & 0x00200000U) != 0; /* PF_KTHREAD never demotes off VIP */
        return (!is_kth && hog) ? CLASS_INTERACTIVE : CLASS_SHELL_WM;
    }

    /* Early PF_KTHREAD fast-out: kworkers skip ~20 user-space bpf_strncmp calls! */
    if ((p->flags & 0x00200000U) != 0)
        return (p->static_prio >= 125) ? CLASS_BATCH_BG : CLASS_INTERACTIVE;

    /* Auto-promote entire TGID when dxvk/vkd3d/gamescope threads appear (zero-config Proton/Wine!) */
    if (comm_prefix(p->comm, "dxvk", 4) ||
        comm_prefix(p->comm, "vkd3d", 5) ||
        comm_prefix(p->comm, "gamescope", 9)) {
        if (!hog) {
            __u64 *exp = bpf_map_lookup_elem(&auto_game_tgid_map, &tgid);
            if (!exp || now + 2000000000ULL > *exp) {
                __u64 new_exp = now + AUTO_GAME_TTL_NS;
                bpf_map_update_elem(&auto_game_tgid_map, &tgid, &new_exp, BPF_ANY);
            }
            return CLASS_GAME_FG;
        }
        return CLASS_INTERACTIVE;
    }

    /* Wine/Proton plumbing (wineserver, winedevice, tray apps, the proton script) serves the
     * game but is not the game: it never takes the game tier and never sets the game latch.
     * The game itself is a daemon-confirmed TGID hint or a dxvk/vkd3d TGID above. Kept
     * interactive (never hog-demoted) so wineserver round trips stay fast under compiles. */
    if (comm_prefix(p->comm, "wine", 4) ||
        comm_prefix(p->comm, "proton", 6))
        return CLASS_INTERACTIVE;

    __u64 *auto_exp = bpf_map_lookup_elem(&auto_game_tgid_map, &tgid);
    if (auto_exp && now < *auto_exp)
        return hog ? CLASS_INTERACTIVE : CLASS_GAME_FG;

    /* 3. Background work always batches; compilers batch ONLY while a game is active.
     * nfua-searchd is not listed: its indexer runs at nice +10 (batch via step 4), while its
     * query thread answers the Start menu and must stay interactive. */
    if (comm_eq(p->comm, "dpkg", 5) ||
        comm_eq(p->comm, "zstd", 5) ||
        comm_eq(p->comm, "nfua-arcworker", 15))
        return CLASS_BATCH_BG;
    /* Capture runs at nice +10 but must keep up with the game's frames: interactive, never
     * batch (the daemon also hints its whole TGID and fences it off the game CCD). */
    if (comm_eq(p->comm, "nfua-capture-d", 15))
        return CLASS_INTERACTIVE;

    if (game_active && (
        comm_eq(p->comm, "rustc", 6) ||
        comm_eq(p->comm, "cargo", 6) ||
        comm_eq(p->comm, "cc1", 4) ||
        comm_eq(p->comm, "cc1plus", 8) ||
        comm_eq(p->comm, "clang", 6) ||
        comm_eq(p->comm, "ld", 3) ||
        comm_eq(p->comm, "lld", 4) ||
        comm_eq(p->comm, "ninja", 6) ||
        comm_eq(p->comm, "make", 5) ||
        comm_eq(p->comm, "go", 3) ||
        comm_eq(p->comm, "ffmpeg", 7) ||
        comm_eq(p->comm, "7z", 3) ||
        comm_eq(p->comm, "7za", 4) ||
        comm_eq(p->comm, "7zz", 4) ||
        comm_eq(p->comm, "xz", 3) ||
        comm_eq(p->comm, "tar", 4)))
        return CLASS_BATCH_BG;

    /* 4. Nice priority (never classify generic nice<=-5 daemons as CLASS_GAME_FG!) */
    if (p->static_prio >= 125)
        return CLASS_BATCH_BG;
    if (p->static_prio <= 115)
        return hog ? CLASS_INTERACTIVE : CLASS_SHELL_WM;

    /* 5. Dynamic sustained CPU-hog detection (never demote PF_KTHREAD workers or the NFUA
     * desktop's own processes, whose bursts are user-facing). */
    if ((p->flags & 0x00200000U) == 0 &&
        tctx && tctx->sleep_score == 0 && tctx->ewma_run_ns > 20000000ULL &&
        !comm_prefix(p->comm, "nfua-", 5))
        return CLASS_BATCH_BG;

    return CLASS_INTERACTIVE;
}

__attribute__((noinline)) s32 pick_idle_smt_free(
    struct task_struct *p __arg_trusted,
    __u64 mask,
    s32 limit,
    s32 prefer_cpu
)
{
    /* Use kernel's precomputed idle_smtmask (zero per-CPU cpu_topo_map lookups!) */
    if (limit <= 0 || limit > 64)
        return -1;
    const struct cpumask *smt_mask = scx_bpf_get_idle_smtmask();
    struct bpf_iter_num it;
    int *vp;
    s32 chosen = -1;

    if (!smt_mask)
        return -1;
    if (bpf_cpumask_empty(smt_mask)) {
        scx_bpf_put_idle_cpumask(smt_mask);
        return -1;
    }

    if (prefer_cpu >= 0 && prefer_cpu < limit &&
        cpu_in_mask(prefer_cpu, mask) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, smt_mask) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, p->cpus_ptr) &&
        scx_bpf_test_and_clear_cpu_idle(prefer_cpu)) {
        scx_bpf_put_idle_cpumask(smt_mask);
        return prefer_cpu;
    }

    s32 start = (prefer_cpu >= 0 && prefer_cpu < limit && cpu_in_mask(prefer_cpu, mask))
        ? (prefer_cpu + 1)
        : (s32)((__u32)p->pid % (__u32)limit);
    if (start >= limit)
        start = 0;

    bpf_iter_num_new(&it, 0, limit);
    while ((vp = bpf_iter_num_next(&it))) {
        s32 off = *vp;
        if (off < 0 || off >= 64)
            break;
        s32 i = start + off;
        if (i >= limit)
            i -= limit;
        if (i < 0 || i >= 64 || i == prefer_cpu)
            continue;
        if ((mask & (1ULL << (__u32)i)) &&
            bpf_cpumask_test_cpu((__u32)i, smt_mask) &&
            bpf_cpumask_test_cpu((__u32)i, p->cpus_ptr) &&
            scx_bpf_test_and_clear_cpu_idle(i)) {
            chosen = i;
            break;
        }
    }
    bpf_iter_num_destroy(&it);
    scx_bpf_put_idle_cpumask(smt_mask);
    return chosen;
}

__attribute__((noinline)) s32 pick_idle_any(
    struct task_struct *p __arg_trusted,
    __u64 mask,
    s32 limit,
    s32 prefer_cpu,
    bool avoid_fg_sib
)
{
    if (limit <= 0 || limit > 64)
        return -1;
    const struct cpumask *idle_mask = scx_bpf_get_idle_cpumask();
    struct bpf_iter_num it;
    int *vp;
    s32 chosen = -1;

    if (!idle_mask)
        return -1;
    /* O(1) fast-out under full saturation (~3ns vs 64 atomic test-and-clears!) */
    if (bpf_cpumask_empty(idle_mask)) {
        scx_bpf_put_idle_cpumask(idle_mask);
        return -1;
    }

    if (prefer_cpu >= 0 && prefer_cpu < limit &&
        cpu_in_mask(prefer_cpu, mask) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, idle_mask) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, p->cpus_ptr) &&
        (!avoid_fg_sib || !sibling_running_fg(prefer_cpu)) &&
        scx_bpf_test_and_clear_cpu_idle(prefer_cpu)) {
        scx_bpf_put_idle_cpumask(idle_mask);
        return prefer_cpu;
    }

    s32 start = (prefer_cpu >= 0 && prefer_cpu < limit && cpu_in_mask(prefer_cpu, mask))
        ? (prefer_cpu + 1)
        : (s32)((__u32)p->pid % (__u32)limit);
    if (start >= limit)
        start = 0;

    bpf_iter_num_new(&it, 0, limit);
    while ((vp = bpf_iter_num_next(&it))) {
        s32 off = *vp;
        if (off < 0 || off >= 64)
            break;
        s32 i = start + off;
        if (i >= limit)
            i -= limit;
        if (i < 0 || i >= 64 || i == prefer_cpu)
            continue;
        if ((mask & (1ULL << (__u32)i)) &&
            bpf_cpumask_test_cpu((__u32)i, idle_mask) &&
            bpf_cpumask_test_cpu((__u32)i, p->cpus_ptr) &&
            (!avoid_fg_sib || !sibling_running_fg(i)) &&
            scx_bpf_test_and_clear_cpu_idle(i)) {
            chosen = i;
            break;
        }
    }
    bpf_iter_num_destroy(&it);
    scx_bpf_put_idle_cpumask(idle_mask);
    return chosen;
}

static __always_inline s32 pick_idle_from_mask(
    struct task_struct *p,
    __u64 mask,
    s32 nr_cpus,
    s32 prefer_cpu,
    bool check_smt,
    bool avoid_fg_sib
)
{
    s32 limit = nr_cpus > 64 ? 64 : nr_cpus;
    if (!mask || limit <= 0)
        return -1;

    if (check_smt) {
        s32 full_core = pick_idle_smt_free(p, mask, limit, prefer_cpu);
        if (full_core >= 0)
            return full_core;
    }
    return pick_idle_any(p, mask, limit, prefer_cpu, avoid_fg_sib);
}

/* Esports-aware idle selection:
 * 1. Strict VIPs (Game main / Vulkan submit / Audio / WM) prefer top AMD prefcore golden cores first.
 * 2. Game threads avoid GPU MSI/MSI-X IRQ core(s) whenever any clean core in the target mask is idle.
 * 3. Falls back to full mask under saturation so no CPU core is ever wasted. */
static __always_inline s32 pick_idle_esports(
    struct task_struct *p,
    const struct nfua_sched_cfg *cfg,
    __u64 mask,
    s32 nr_cpus,
    s32 prefer_cpu,
    bool check_smt,
    bool avoid_fg_sib,
    __u8 cls,
    bool strict_vip
)
{
    __u64 irq_m = (cfg && cls == CLASS_GAME_FG) ? cfg->gpu_irq_mask : 0ULL;
    __u64 clean = mask & ~irq_m;
    if (strict_vip && cfg && cfg->prefcore_top_mask) {
        __u64 gold = (clean ? clean : mask) & cfg->prefcore_top_mask;
        if (gold) {
            s32 g = pick_idle_from_mask(p, gold, nr_cpus, prefer_cpu, check_smt, avoid_fg_sib);
            if (g >= 0)
                return g;
        }
    }
    if (irq_m && clean && clean != mask) {
        s32 c = pick_idle_from_mask(p, clean, nr_cpus, prefer_cpu, check_smt, avoid_fg_sib);
        if (c >= 0)
            return c;
    }
    return pick_idle_from_mask(p, mask, nr_cpus, prefer_cpu, check_smt, avoid_fg_sib);
}

__attribute__((noinline)) s32 find_preempt_victim(
    struct task_struct *p __arg_trusted,
    __u64 search_mask,
    s32 nr_cpus,
    s32 prefer_cpu,
    __u8 wake_cls_flags
)
{
    __u8 wake_cls = wake_cls_flags & 0x7FU;
    bool wake_strict_vip = (wake_cls_flags & 0x80U) != 0;
    s32 limit = nr_cpus > 64 ? 64 : nr_cpus;
    const struct cpumask *online;
    struct bpf_iter_num it;
    int *vp;
    s32 victim = -1;
    s32 inter_cand = -1;
    s32 worker_cand = -1;

    if (!search_mask || limit <= 0)
        return -1;
    /* Short-circuit when only batch victims are eligible and zero batch tasks are running! */
    if (wake_cls >= CLASS_GAME_FG && !wake_strict_vip && g_batch.active_tasks <= 0)
        return -1;

    __u64 now = scx_bpf_now();
    online = scx_bpf_get_online_cpumask();
    if (!online)
        return -1;

    if (prefer_cpu >= 0 && prefer_cpu < limit &&
        cpu_in_mask(prefer_cpu, search_mask) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, online) &&
        bpf_cpumask_test_cpu((__u32)prefer_cpu, p->cpus_ptr)) {
        struct nfua_cpu_state *pst = get_cpu_state(prefer_cpu);
        if (pst && now > (pst->last_kick_ns + 50000ULL)) {
            if (pst->cur_class == CLASS_BATCH_BG ||
                ((wake_cls == CLASS_AUDIO_RT || wake_cls == CLASS_SHELL_WM) &&
                 pst->cur_class == CLASS_INTERACTIVE) ||
                (wake_strict_vip && pst->cur_class == CLASS_GAME_FG && pst->cur_is_worker)) {
                pst->last_kick_ns = now;
                scx_bpf_put_cpumask(online);
                return prefer_cpu;
            }
        }
    }

    s32 start = (prefer_cpu >= 0 && prefer_cpu < limit && cpu_in_mask(prefer_cpu, search_mask))
        ? (prefer_cpu + 1)
        : (s32)((__u32)p->pid % (__u32)limit);
    if (start >= limit)
        start = 0;

    bpf_iter_num_new(&it, 0, limit);
    while ((vp = bpf_iter_num_next(&it))) {
        s32 off = *vp;
        if (off < 0 || off >= 64)
            break;
        s32 i = start + off;
        if (i >= limit)
            i -= limit;
        if (i < 0 || i >= 64 || i == prefer_cpu)
            continue;
        if (!(search_mask & (1ULL << (__u32)i)))
            continue;
        if (!bpf_cpumask_test_cpu((__u32)i, online) ||
            !bpf_cpumask_test_cpu((__u32)i, p->cpus_ptr))
            continue;
        struct nfua_cpu_state *st = get_cpu_state(i);
        if (!st || now <= (st->last_kick_ns + 50000ULL))
            continue;
        if (st->cur_class == CLASS_BATCH_BG) {
            st->last_kick_ns = now;
            victim = i;
            break;
        }
        if ((wake_cls == CLASS_AUDIO_RT || wake_cls == CLASS_SHELL_WM) &&
            st->cur_class == CLASS_INTERACTIVE && inter_cand < 0)
            inter_cand = i;
        if (wake_strict_vip && st->cur_class == CLASS_GAME_FG && st->cur_is_worker && worker_cand < 0)
            worker_cand = i;
    }
    bpf_iter_num_destroy(&it);
    scx_bpf_put_cpumask(online);

    if (victim >= 0)
        return victim;
    s32 chosen = (inter_cand >= 0) ? inter_cand : worker_cand;
    if (chosen >= 0) {
        struct nfua_cpu_state *cst = get_cpu_state(chosen);
        if (cst)
            cst->last_kick_ns = now;
    }
    return chosen;
}

static __always_inline __u64 slice_for_class(
    __u8 cls,
    const struct nfua_sched_cfg *cfg,
    bool game_active,
    bool sleep_sensitive
)
{
    if (!cfg)
        return 3000000ULL;
    switch (cls) {
    case CLASS_AUDIO_RT:
        return cfg->slice_audio_ns ? (__u64)cfg->slice_audio_ns : 1000000ULL;
    case CLASS_SHELL_WM:
        return cfg->slice_wm_ns ? (__u64)cfg->slice_wm_ns : 1500000ULL;
    case CLASS_GAME_FG:
        return cfg->slice_game_ns ? (__u64)cfg->slice_game_ns : 3000000ULL;
    case CLASS_BATCH_BG:
        if (!game_active && cfg->mode == MODE_BALANCED)
            return 6000000ULL;
        return cfg->slice_batch_ns ? (__u64)cfg->slice_batch_ns : 2500000ULL;
    default:
        if (!game_active && !sleep_sensitive && cfg->mode == MODE_BALANCED)
            return 4000000ULL;
        return cfg->slice_inter_ns ? (__u64)cfg->slice_inter_ns : 2500000ULL;
    }
}

static __always_inline __u64 weight_for_class(
    __u8 cls,
    const struct nfua_sched_cfg *cfg,
    bool game_active
)
{
    switch (cls) {
    case CLASS_AUDIO_RT:
        return 400ULL;
    case CLASS_SHELL_WM:
        return 300ULL;
    case CLASS_GAME_FG:
        return (cfg && cfg->game_weight) ? (__u64)cfg->game_weight : 200ULL;
    case CLASS_BATCH_BG:
        if (!game_active && cfg && cfg->mode == MODE_BALANCED)
            return 50ULL;
        return (cfg && cfg->batch_weight) ? (__u64)cfg->batch_weight : 25ULL;
    default:
        return 100ULL;
    }
}

/* Non-VIP game workers never hold a CPU longer than 3 ms (2.5 ms in packed X3D mode), whatever
 * the mode's game slice: Xorg's InputThread / nfua-wm / audio wakeups can preempt them, and a
 * worker burst can never park a render or main thread for a whole frame. */
static __always_inline __u64 cap_game_worker_slice(
    __u8 cls,
    bool strict_vip,
    const struct nfua_sched_cfg *cfg,
    __u64 slice
)
{
    if (cls != CLASS_GAME_FG || strict_vip)
        return slice;
    __u64 cap = (cfg && cfg->ccd_game_isolate == 1) ? WORKER_SLICE_PACK_NS : WORKER_SLICE_MAX_NS;
    return slice > cap ? cap : slice;
}

/* .dispatch found nothing and @prev keeps the CPU: give it its own class slice. Left alone, the
 * kernel refills SCX_SLICE_DFL (20 ms) here, which silently turns every 1-3 ms slice into 20 ms
 * on a CPU whose queues are empty. scx_bpf_task_set_slice() exists on 7.0 and 7.3 (direct
 * write on 7.3 while we hold prev's rq); the plain store is the fallback the cpu-form ops still
 * allow on both. */
static __always_inline void refill_prev_slice(
    struct task_struct *prev,
    const struct nfua_sched_cfg *cfg,
    __u64 now
)
{
    if (!prev)
        return;
    if (!(prev->scx.flags & nfua_enum(enum scx_ent_flags, SCX_TASK_QUEUED)))
        return;
    if (prev->scx.slice)
        return;
    struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, prev, NULL, 0);
    __u8 cls = (tctx && tctx->cached_class >= CLASS_AUDIO_RT && tctx->cached_class <= CLASS_BATCH_BG)
        ? tctx->cached_class
        : CLASS_INTERACTIVE;
    bool strict_vip = tctx && tctx->cached_strict_vip;
    __u64 slice = slice_for_class(cls, cfg, game_is_active(now), tctx && tctx->sleep_score >= 3);
    slice = cap_game_worker_slice(cls, strict_vip, cfg, slice);
    if (bpf_ksym_exists(scx_bpf_task_set_slice))
        scx_bpf_task_set_slice(prev, slice);
    else
        prev->scx.slice = slice;
}

/* Runnable-age floor for one shared DSQ: the first task (in dispatch order, AGE_SCAN_DEPTH
 * deep) that has waited past its class limit is moved to this CPU when it may run here, or
 * straight into the local DSQ of a CPU it may run on (an idle one first). Local DSQs run before
 * any .dispatch, so that CPU runs it next however busy it is. Returns 1 when the task moved to
 * this CPU, 2 when it moved to another CPU, 0 when nothing aged. */
__attribute__((noinline)) int age_rescue_dsq(s32 cpu, __u64 dsq_id, __u64 now)
{
    struct bpf_iter_scx_dsq it;
    struct task_struct *p;
    int seen = 0;
    int moved = 0;

    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return 0;
    if (scx_bpf_dsq_nr_queued(dsq_id) <= 0)
        return 0;
    if (bpf_iter_scx_dsq_new(&it, dsq_id, 0) == 0) {
        while ((p = bpf_iter_scx_dsq_next(&it))) {
            if (++seen > AGE_SCAN_DEPTH)
                break;
            struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, NULL, 0);
            if (!tctx || !tctx->enq_ns || now <= tctx->enq_ns)
                continue;
            __u64 limit = (tctx->cached_class == CLASS_BATCH_BG) ? AGE_BATCH_NS : AGE_FG_NS;
            if (now - tctx->enq_ns < limit)
                continue;
            if (bpf_cpumask_test_cpu((__u32)cpu, p->cpus_ptr)) {
                if (scx_bpf_dsq_move(&it, p, SCX_DSQ_LOCAL, 0)) {
                    stat_inc(STAT_RESCUE);
                    moved = 1;
                    break;
                }
                continue;
            }
            s32 tcpu = scx_bpf_pick_any_cpu(p->cpus_ptr, 0);
            if (tcpu >= 0 && tcpu < NFUA_MAX_CPUS &&
                scx_bpf_dsq_move(&it, p, SCX_DSQ_LOCAL_ON | (u64)tcpu, 0)) {
                scx_bpf_kick_cpu(tcpu, SCX_KICK_IDLE);
                stat_inc(STAT_RESCUE);
                moved = 2;
                break;
            }
        }
    }
    bpf_iter_scx_dsq_destroy(&it);
    return moved;
}

/* One rescue pass over every shared DSQ, on one CPU at a time, every AGE_SCAN_NS. One aged task
 * per pass; true when it now sits in this CPU's local DSQ. */
static __always_inline bool age_rescue(s32 cpu, __u64 now)
{
    __u64 due = g_age.next_scan_ns;
    if (now < due)
        return false;
    if (__sync_val_compare_and_swap(&g_age.next_scan_ns, due, now + AGE_SCAN_NS) != due)
        return false;
    #pragma unroll
    for (int k = 0; k < 7; k++) {
        int r = age_rescue_dsq(cpu, DSQ_FAST_DOMAIN + (__u64)k, now);
        if (r)
            return r == 1;
    }
    return false;
}

static __always_inline void record_class_stat(__u8 cls)
{
    switch (cls) {
    case CLASS_AUDIO_RT:
        stat_inc(STAT_AUDIO);
        break;
    case CLASS_SHELL_WM:
        stat_inc(STAT_SHELL_WM);
        break;
    case CLASS_GAME_FG:
        stat_inc(STAT_GAME);
        break;
    case CLASS_BATCH_BG:
        stat_inc(STAT_BATCH);
        break;
    default:
        stat_inc(STAT_INTER);
        break;
    }
}

/*
 * P0-1 Share-based Anti-Starvation Pass (Fable High audit fix):
 * 1 dispatch in 16 per CPU rotates across all 6 DSQs (10..15) so NO queue can starve past
 * ~80-150ms regardless of queue depth K (even with 500 queued tasks or Battery mode E-core VIPs),
 * while respecting CCD0 sanctuary (skips DSQ_BATCH_DOMAIN on CCD0 during ccd_iso) and P-core
 * game sanctuary (skips DSQ_SLOW_DOMAIN on P-cores while game_active).
 */
static __always_inline bool antistarve_rotate(
    s32 cpu,
    const struct nfua_sched_cfg *cfg,
    bool fast,
    bool ccd_iso,
    bool game_active,
    __u64 now
)
{
    struct nfua_cpu_state *st = get_cpu_state(cpu);
    if (!st)
        return false;
    __u32 n = ++st->disp_seq;
    if (n & 15U)
        return false;
    /* Never waste a fresh SCX_KICK_PREEMPT meant for a VIP Audio/WM/Game wakeup! */
    if (now < st->last_kick_ns + 500000ULL)
        return false;

    bool on_ccd0_iso = ccd_iso && cfg && cpu_in_mask(cpu, cfg->ccd0_mask);
    /* In strict X3D esports mode, defer rotation while VIP queue is active except 1-in-32
     * so CCD0-pinned DSQ_LLC_0 / DSQ_WORKER_FIFO tasks can never hit the 15s watchdog. */
    if (on_ccd0_iso && cfg->ccd_game_isolate == 1 &&
        scx_bpf_dsq_nr_queued(DSQ_FAST_DOMAIN) > 0 && (n & 31U) != 0)
        return false;
    bool on_ccd1_strict_iso = ccd_iso && cfg && cfg->ccd_game_isolate == 1 &&
                              cpu_in_mask(cpu, cfg->ccd_other_mask);
    bool skip_slow = fast && cfg && cfg->has_asymmetric && game_active &&
                     !slow_dsq_starved(now, STARVE_SLOW_P_NS);
    __u32 base_idx = (n >> 4) % 7U;

    #pragma unroll
    for (int k = 0; k < 7; k++) {
        __u32 off = (base_idx + (__u32)k) % 7U;
        __u64 dsq = DSQ_FAST_DOMAIN + (__u64)off;
        if (on_ccd0_iso && (dsq == DSQ_BATCH_DOMAIN || dsq == DSQ_LLC_1))
            continue;
        if (on_ccd1_strict_iso && (dsq == DSQ_FAST_DOMAIN || dsq == DSQ_LLC_0))
            continue;
        if (dsq == DSQ_SLOW_DOMAIN && skip_slow)
            continue;
        if (scx_bpf_dsq_nr_queued(dsq) > 0 && scx_bpf_dsq_move_to_local(dsq)) {
            if (dsq == DSQ_BATCH_DOMAIN)
                note_batch_drain(now);
            else if (dsq == DSQ_SLOW_DOMAIN)
                note_slow_drain(now);
            return true;
        }
    }
    return false;
}

__attribute__((noinline)) s32 try_fast_idle_pair(
    struct task_struct *p __arg_trusted,
    __u64 mask,
    s32 hint1,
    s32 hint2
)
{
    /* Read-only idle_mask pre-check avoids 2 blind LOCK BTR RFO bounces on busy CPUs! */
    const struct cpumask *idle_mask = scx_bpf_get_idle_cpumask();
    if (!idle_mask)
        return -1;
    s32 chosen = -1;
    if (hint1 >= 0 && hint1 < 64 && cpu_in_mask(hint1, mask) &&
        bpf_cpumask_test_cpu((__u32)hint1, idle_mask) &&
        bpf_cpumask_test_cpu((__u32)hint1, p->cpus_ptr) &&
        scx_bpf_test_and_clear_cpu_idle(hint1)) {
        chosen = hint1;
    } else if (hint2 != hint1 && hint2 >= 0 && hint2 < 64 && cpu_in_mask(hint2, mask) &&
        bpf_cpumask_test_cpu((__u32)hint2, idle_mask) &&
        bpf_cpumask_test_cpu((__u32)hint2, p->cpus_ptr) &&
        scx_bpf_test_and_clear_cpu_idle(hint2)) {
        chosen = hint2;
    }
    scx_bpf_put_idle_cpumask(idle_mask);
    return chosen;
}

s32 BPF_STRUCT_OPS(nfua_select_cpu, struct task_struct *p, s32 prev_cpu, u64 wake_flags)
{
    (void)ctx;
    struct nfua_sched_cfg *cfg = get_cfg();
    struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, NULL, 0);
    __u64 now = scx_bpf_now();
    __u8 cls = classify_task(p, tctx, cfg, now);
    bool strict_vip;
    if (tctx) {
        if (now >= tctx->class_valid_until_ns) {
            tctx->cached_class = cls;
            tctx->cached_strict_vip = is_ccd0_strict_vip(p, cls) ? 1 : 0;
            tctx->class_valid_until_ns = now + CLASS_CACHE_NS;
        }
        strict_vip = (tctx->cached_strict_vip != 0);
    } else {
        strict_vip = is_ccd0_strict_vip(p, cls);
    }
    bool game_active = game_is_active(now);
    bool sleep_sensitive = (tctx && tctx->sleep_score >= 3);
    __u64 slice = slice_for_class(cls, cfg, game_active, sleep_sensitive);
    slice = cap_game_worker_slice(cls, strict_vip, cfg, slice);
    bool is_idle = false;
    bool check_smt = cfg && (cfg->has_smt != 0);
    bool avoid_fg_sib = (cls == CLASS_BATCH_BG) && passive_shield_active(cfg);
    s32 cpu = prev_cpu;
    /* Linux 7.3+ SCX_ENQ_IMMED: guarantees a multi-CPU task dispatched to SCX_DSQ_LOCAL
     * either starts immediately or bounces right back into ops.enqueue() instead of
     * lingering trapped behind another thread's slice on a raced-busy core. */
    u64 immed = nfua_immed_flag();

    if (cls == CLASS_GAME_FG)
        touch_game_latch(now);
    /* Waking up: the runnable-age clock starts here (see age_rescue_dsq). */
    if (tctx)
        tctx->enq_ns = now;

    if (p->nr_cpus_allowed == 1) {
        cpu = scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
        if (is_idle) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, 0);
        }
        return cpu;
    }

    /* SCX_WAKE_SYNC waker locality: prefer waker's CPU within same LLC (or for strict VIPs)
     * so secondary CCD1 game workers aren't pulled across Infinity Fabric by CCD0 futex wakes! */
    s32 waker_cpu = (s32)bpf_get_smp_processor_id();
    bool sync_wake = (wake_flags & nfua_enum(enum scx_wake_flags, SCX_WAKE_SYNC)) != 0;
    s32 prefer = prev_cpu;
    if (sync_wake && cls <= CLASS_INTERACTIVE && waker_cpu >= 0 && waker_cpu < NFUA_MAX_CPUS &&
        bpf_cpumask_test_cpu((__u32)waker_cpu, p->cpus_ptr) &&
        (strict_vip || !cfg || cfg->llc_count <= 1 ||
         cpu_llc_id(waker_cpu) == cpu_llc_id(prev_cpu)))
        prefer = waker_cpu;

    /* Case A: Hybrid asymmetric (P-cores + E-cores) */
    if (cfg && cfg->has_asymmetric) {
        s32 nr = (s32)(cfg->nr_cpus ? cfg->nr_cpus : 64);

        if (cls == CLASS_AUDIO_RT || cls == CLASS_SHELL_WM || cls == CLASS_GAME_FG ||
            (cls == CLASS_INTERACTIVE && cfg->mode != MODE_BATTERY)) {
            s32 fast = pick_idle_from_mask(p, cfg->fast_cpu_mask, nr, prefer, check_smt, false);
            if (fast >= 0) {
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return fast;
            }
            bool ecore_only_vip = (cls <= CLASS_GAME_FG) &&
                (p->nr_cpus_allowed < (int)(cfg->nr_online_cpus ? cfg->nr_online_cpus : 1)) &&
                !task_has_online_in_mask(p, cfg->fast_cpu_mask, nr);
            if ((cls == CLASS_GAME_FG && cfg->game_elastic_spill) || cls == CLASS_INTERACTIVE ||
                ecore_only_vip) {
                /* E-cores have no SMT: skip SMT scan! */
                s32 slow = pick_idle_from_mask(p, cfg->slow_cpu_mask, nr, prefer, false, false);
                if (slow >= 0) {
                    if (cls == CLASS_GAME_FG && !ecore_only_vip)
                        stat_inc(STAT_SPILL);
                    stat_inc(STAT_LOCAL_FAST);
                    scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                    return slow;
                }
            }
            if (prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
                cpu_is_online_safe(prev_cpu) &&
                bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr))
                return prev_cpu;
            return scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
        }

        s32 slow = pick_idle_from_mask(p, cfg->slow_cpu_mask, nr, prev_cpu, false, false);
        if (slow >= 0) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
            return slow;
        }
        bool pcore_headroom = !game_active;
        if ((cfg->allow_batch_on_fast && pcore_headroom) || cls != CLASS_BATCH_BG) {
            s32 fast = pick_idle_from_mask(p, cfg->fast_cpu_mask, nr, prev_cpu, check_smt, avoid_fg_sib);
            if (fast >= 0) {
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return fast;
            }
        }
        if (prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
            cpu_is_online_safe(prev_cpu) &&
            bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr))
            return prev_cpu;
        return scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
    }

    /* Case B: Dual-CCD Asymmetric Isolation (1=Always, 2=Dynamic on batch contention) */
    if (ccd_iso_for_class(cfg, cls, now)) {
        s32 nr = (s32)(cfg->nr_cpus ? cfg->nr_cpus : 64);
        /* Keep non-game interactive helpers off CCD0 so CCD0 stays a pure Game/Audio/WM sanctuary! */
        bool prefer_ccd0 = (cls <= CLASS_GAME_FG);
        __u64 primary = prefer_ccd0 ? cfg->ccd0_mask : cfg->ccd_other_mask;
        __u64 secondary = prefer_ccd0 ? cfg->ccd_other_mask : cfg->ccd0_mask;
        s32 cur_hint = prefer >= 0 ? prefer : waker_cpu;

        /* O(1) L1/L2 cache-hot direct idle fast-path (no cpumask refcount or loop!) */
        if (!check_smt && !avoid_fg_sib) {
            __u64 fast_m = (cls == CLASS_GAME_FG && cfg->gpu_irq_mask &&
                            (primary & ~cfg->gpu_irq_mask))
                ? (primary & ~cfg->gpu_irq_mask)
                : primary;
            s32 fast_hit = try_fast_idle_pair(p, fast_m, cur_hint, prev_cpu);
            if (fast_hit >= 0) {
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return fast_hit;
            }
        }

        s32 c = pick_idle_esports(p, cfg, primary, nr, cur_hint, check_smt, avoid_fg_sib, cls, strict_vip);
        if (c >= 0) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
            return c;
        }
        /* In strict esports mode (ccd_game_isolate == 1) while a game is active:
         *  - Audio/WM + Game main thread (pid==tgid) & hot GPU render/submit threads stay
         *    STRICTLY glued to CCD0's single L3 cache (zero Infinity Fabric hops!).
         *  - Secondary game worker threads prefer CCD0 first (staying inside CCD0 L3 whenever
         *    any CCD0 core is idle), and elastically spill to idle CCD1 cores ONLY when all
         *    CCD0 cores are genuinely saturated (so >8-thread bursts like OW2 teamfights or
         *    Deadlock shader compiles keep full 16-core throughput!).
         *  - Non-VIP tasks (Interactive & Batch) stay strictly on CCD1. */
        __u32 nr_onl = cfg->nr_online_cpus ? cfg->nr_online_cpus : 1;
        bool ccd0_disallowed = prefer_ccd0 &&
            (p->nr_cpus_allowed < (int)nr_onl) &&
            !task_has_online_in_mask(p, cfg->ccd0_mask, nr);
        bool allow_secondary = prefer_ccd0
            ? (cfg->ccd_game_isolate != 1 || !strict_vip || ccd0_disallowed)
            : (!game_active || (cls != CLASS_BATCH_BG && cfg->ccd_game_isolate != 1));
        if (allow_secondary) {
            s32 c2 = pick_idle_from_mask(p, secondary, nr, waker_cpu, check_smt, avoid_fg_sib);
            if (c2 >= 0) {
                if (prefer_ccd0 && !ccd0_disallowed)
                    stat_inc(STAT_SPILL);
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return c2;
            }
        }
        if (prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
            cpu_is_online_safe(prev_cpu) &&
            bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr) &&
            (!strict_vip || cfg->ccd_game_isolate != 1 || ccd0_disallowed ||
             cpu_in_mask(prev_cpu, primary)))
            return prev_cpu;
        /* A strict CCD0 VIP waits in DSQ_FAST_DOMAIN for a CCD0 CPU: never let the default
         * picker claim (and IPI) an idle CCD1 CPU it is not going to run on. */
        if (strict_vip && cfg->ccd_game_isolate == 1 && !ccd0_disallowed &&
            prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
            cpu_is_online_safe(prev_cpu) &&
            bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr))
            return prev_cpu;
        /* Terminal fallback: never fall through from Case B into Case C/D! */
        return scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
    }

    /* Case C: Symmetric Multi-LLC (L3 cache locality across both CCDs) */
    if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1) {
        s32 nr = (s32)(cfg->nr_cpus ? cfg->nr_cpus : 64);
        __u32 nr_onl = cfg->nr_online_cpus ? cfg->nr_online_cpus : 1;
        bool vip_ccd0_ok = strict_vip && cfg->ccd0_mask &&
            (p->nr_cpus_allowed >= (int)nr_onl || task_has_online_in_mask(p, cfg->ccd0_mask, nr));
        /* Deterministic VIP co-location: keep strict VIPs (Game main, vkd3d/dxvk submit,
         * Xorg/nvidia, Audio — ~3-4 threads total) on CCD0 next to GPU IRQs so the frame
         * submission pipeline NEVER RNG-lands on CCD1 across Infinity Fabric, while all
         * secondary game workers stay freely L3-sticky across all 16 cores (zero packing!). */
        __u64 same_llc = vip_ccd0_ok
            ? (cfg->ccd0_mask & cfg->fast_cpu_mask)
            : (cpu_llc_mask(prefer, cfg->fast_cpu_mask) & cfg->fast_cpu_mask);
        /* O(1) L1/L2 cache-hot direct idle fast-path inside task's target LLC! */
        if (!check_smt && !avoid_fg_sib) {
            __u64 fast_m = (cls == CLASS_GAME_FG && cfg->gpu_irq_mask &&
                            (same_llc & ~cfg->gpu_irq_mask))
                ? (same_llc & ~cfg->gpu_irq_mask)
                : same_llc;
            s32 fast_hit = try_fast_idle_pair(p, fast_m, prefer, prev_cpu);
            if (fast_hit >= 0) {
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return fast_hit;
            }
        }
        s32 local_ccd = pick_idle_esports(p, cfg, same_llc, nr, prefer, check_smt, avoid_fg_sib, cls, strict_vip);
        if (local_ccd >= 0) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
            return local_ccd;
        }
        __u64 other_llc = cfg->fast_cpu_mask & ~same_llc;
        if (other_llc) {
            s32 remote_ccd = pick_idle_from_mask(p, other_llc, nr, prefer, check_smt, avoid_fg_sib);
            if (remote_ccd >= 0) {
                stat_inc(STAT_LOCAL_FAST);
                scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
                return remote_ccd;
            }
        }
        if (prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
            cpu_is_online_safe(prev_cpu) &&
            bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr))
            return prev_cpu;
        cpu = scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
        if (is_idle) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
        }
        return cpu;
    }

    /* Case D: Uniform topology (1-CCD / single-LLC, including SMT ON + >64 CPU fallback!) */
    if (cfg && cfg->nr_cpus <= 64 &&
        (avoid_fg_sib ||
         (cls <= CLASS_GAME_FG && (cfg->gpu_irq_mask || cfg->prefcore_top_mask)))) {
        s32 nr = (s32)(cfg->nr_cpus ? cfg->nr_cpus : 64);
        s32 u = pick_idle_esports(p, cfg, cfg->fast_cpu_mask, nr, prefer, check_smt, avoid_fg_sib, cls, strict_vip);
        if (u >= 0) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
            return u;
        }
        if (prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS &&
            cpu_is_online_safe(prev_cpu) &&
            bpf_cpumask_test_cpu((__u32)prev_cpu, p->cpus_ptr))
            return prev_cpu;
    }

    cpu = scx_bpf_select_cpu_dfl(p, prev_cpu, wake_flags, &is_idle);
    if (is_idle) {
        stat_inc(STAT_LOCAL_FAST);
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, immed);
    }
    return cpu;
}

/* Truly migration-disabled (can only run on its current CPU). The BPF prolog itself disables
 * migration for the current task (CONFIG_PREEMPT_RCU, set on both target kernels), so a count
 * of 1 on the current task is ours, not the task's (same rule as the kernel's
 * is_bpf_migration_disabled()). */
static __always_inline bool task_migration_disabled(struct task_struct *p)
{
    unsigned short md = p->migration_disabled;
    if (md == 1)
        return p != bpf_get_current_task_btf();
    return md != 0;
}

static __always_inline bool shared_work_queued(void)
{
    return (scx_bpf_dsq_nr_queued(DSQ_FAST_DOMAIN) | scx_bpf_dsq_nr_queued(DSQ_INTER_DOMAIN) |
            scx_bpf_dsq_nr_queued(DSQ_SLOW_DOMAIN) | scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) |
            scx_bpf_dsq_nr_queued(DSQ_LLC_0) | scx_bpf_dsq_nr_queued(DSQ_LLC_1) |
            scx_bpf_dsq_nr_queued(DSQ_WORKER_FIFO)) > 0;
}

void BPF_STRUCT_OPS(nfua_enqueue, struct task_struct *p, u64 enq_flags)
{
    (void)ctx;
    struct nfua_sched_cfg *cfg = get_cfg();
    struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, NULL, 0);
    __u64 now = scx_bpf_now();
    u64 immed = nfua_immed_flag();
    bool is_reenq = (enq_flags & nfua_enum(enum scx_enq_flags, SCX_ENQ_REENQ)) != 0;
    /* Strip SCX_ENQ_IMMED for all non-local DSQ and 1-CPU pinned inserts (scx_vet_enq_flags) */
    u64 base_enq_flags = enq_flags & ~immed;
    bool cpu_selected = (enq_flags & nfua_enum(enum scx_enq_flags, SCX_ENQ_CPU_SELECTED)) != 0;

    /* Exiting task (SCX_OPS_ENQ_EXITING): it stays on its own CPU, where the kernel would have
     * put it, but with a short explicit slice instead of a 20 ms SCX_SLICE_DFL refill. It skips
     * classification, so a dying game thread never re-arms the game latch or CCD isolation. A
     * local DSQ always drains before .dispatch, so it can never wait behind shared queues. */
    if (p->flags & NFUA_PF_EXITING) {
        __u64 xslice = EXIT_SLICE_NS;
        if (is_reenq && p->scx.slice && p->scx.slice < xslice)
            xslice = p->scx.slice;
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, xslice, base_enq_flags);
        return;
    }

    __u8 cls;
    bool strict_vip;
    if (cpu_selected && tctx &&
        tctx->cached_class >= CLASS_AUDIO_RT && tctx->cached_class <= CLASS_BATCH_BG) {
        cls = tctx->cached_class;
        strict_vip = (tctx->cached_strict_vip != 0);
    } else {
        cls = classify_task(p, tctx, cfg, now);
        if (tctx) {
            if (now >= tctx->class_valid_until_ns || tctx->cached_class != cls) {
                tctx->cached_class = cls;
                tctx->cached_strict_vip = is_ccd0_strict_vip(p, cls) ? 1 : 0;
                tctx->class_valid_until_ns = now + CLASS_CACHE_NS;
            }
            strict_vip = (tctx->cached_strict_vip != 0);
        } else {
            strict_vip = is_ccd0_strict_vip(p, cls);
        }
    }

    if (cls == CLASS_GAME_FG)
        touch_game_latch(now);

    bool game_active = game_is_active(now);
    bool bursty = !tctx || (tctx->sleep_score >= 2);
    bool sleep_sensitive = (tctx && tctx->sleep_score >= 3);
    __u64 slice = slice_for_class(cls, cfg, game_active, sleep_sensitive);
    slice = cap_game_worker_slice(cls, strict_vip, cfg, slice);
    /* A re-enqueue (7.0 cpu_release on every RT preemption) keeps what is left of the slice.
     * Refilling here let the task preempted by a frequent RT waker (an IRQ thread, a PipeWire
     * data loop) restart a full slice at the front of the local DSQ on every wakeup, so it held
     * that CPU forever and every other task pinned there hit the 15 s watchdog. */
    if (is_reenq && p->scx.slice && p->scx.slice < slice)
        slice = p->scx.slice;
    bool check_smt = cfg && (cfg->has_smt != 0);
    s32 prev_cpu = scx_bpf_task_cpu(p);

    /* Runnable-age clock: starts when the task becomes runnable, and survives SCX_ENQ_REENQ
     * bounces (RT preemption on 7.0 re-enqueues whole local DSQs through cpu_release). */
    if (tctx && !is_reenq)
        tctx->enq_ns = now;

    /* Migration-disabled tasks reach us too (SCX_OPS_ENQ_MIGRATION_DISABLED): they can only
     * run where they are, so they take the local path like a 1-CPU task, never the budget. */
    bool migr_off = task_migration_disabled(p);
    bool one_cpu = p->nr_cpus_allowed == 1 || migr_off;
    bool local_ok = one_cpu;
    if (one_cpu && !is_reenq && !migr_off) {
        /* Local-admission budget: a CPU whose local DSQ never drains never runs .dispatch, so
         * shared DSQs (and the age floor) would never get it. After a burst of pinned inserts
         * with shared work waiting, pinned tasks take the shared path until it dispatches.
         * Re-enqueues are not new admissions (already counted): they stay local, or an RT
         * waker on that CPU would bounce its pinned tasks between local and shared forever. */
        bool kth = (p->flags & 0x00200000U) != 0;
        struct nfua_cpu_state *lst = get_cpu_state(prev_cpu);
        if (lst) {
            __u32 burst = lst->local_burst + 1;
            lst->local_burst = burst;
            if (burst > (kth ? LOCAL_BURST_MAX_KTH : LOCAL_BURST_MAX) && shared_work_queued()) {
                local_ok = false;
                stat_inc(STAT_BUDGET);
            }
        }
    }

    if (local_ok) {
        /* Pinned per-CPU kernel workers (kworker, per-CPU irq threads) jump to the head of their CPU's
         * local DSQ; both kthreads and 1-CPU-pinned FG/VIP tasks preempt running batch immediately.
         * Never attach SCX_ENQ_IMMED to 1-CPU pinned tasks (nowhere else to bounce!). */
        bool is_kth = (p->flags & 0x00200000U) != 0; /* PF_KTHREAD */
        u64 ins_flags = base_enq_flags | (is_kth ? nfua_enum(enum scx_enq_flags, SCX_ENQ_HEAD) : 0ULL);
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, ins_flags);
        if ((is_kth || cls <= CLASS_GAME_FG) && prev_cpu >= 0 && prev_cpu < NFUA_MAX_CPUS) {
            struct nfua_cpu_state *pst = get_cpu_state(prev_cpu);
            if (pst && pst->cur_class == CLASS_BATCH_BG)
                scx_bpf_kick_cpu(prev_cpu, SCX_KICK_PREEMPT);
            else if (is_kth)
                scx_bpf_kick_cpu(prev_cpu, SCX_KICK_IDLE);
        }
        return;
    }

    bool ccd_iso = ccd_iso_for_class(cfg, cls, now);
    record_class_stat(cls);

    s32 nr = (s32)((cfg && cfg->nr_cpus) ? cfg->nr_cpus : 64);
    s32 cur_cpu = (s32)bpf_get_smp_processor_id();

    /* >64 CPU fallback idle kick when select_cpu was bypassed (first attempt only; never re-arm
     * SCX_ENQ_IMMED on SCX_ENQ_REENQ bounces so reenq_cnt can never escalate to SCX_REENQ_MAX_REPEAT). */
    if (!cpu_selected && !is_reenq && !one_cpu && cfg && cfg->nr_cpus > 64 && cls <= CLASS_GAME_FG) {
        s32 wide_idle = scx_bpf_pick_idle_cpu(p->cpus_ptr, 0);
        if (wide_idle >= 0) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL_ON | (u64)wide_idle, slice, base_enq_flags | immed);
            scx_bpf_kick_cpu(wide_idle, SCX_KICK_IDLE);
            return;
        }
    }

    /* Fast idle kick ONLY on first-attempt enqueues where select_cpu did NOT just scan idle CPUs.
     * On SCX_ENQ_REENQ bounces, fall through to the progress-guaranteeing domain PRIQ/FIFO DSQ
     * (without SCX_ENQ_IMMED) so a task can never ping-pong across busy CPUs and hit SCX_REENQ_MAX_REPEAT. */
    if (!cpu_selected && !is_reenq && !one_cpu && cfg && cfg->nr_cpus <= 64 &&
        (cls <= CLASS_GAME_FG || (cls == CLASS_INTERACTIVE && sleep_sensitive))) {
        s32 idle_fast = -1;

        if (ccd_iso) {
            __u64 pmask = (cls <= CLASS_GAME_FG) ? cfg->ccd0_mask : cfg->ccd_other_mask;
            __u64 smask = (cls <= CLASS_GAME_FG) ? cfg->ccd_other_mask : cfg->ccd0_mask;
            idle_fast = pick_idle_esports(p, cfg, pmask, nr, prev_cpu, check_smt, false, cls, strict_vip);
            /* Strict esports (ccd_game_isolate == 1): keep Audio/WM/Game-main/Render strictly
             * inside CCD0 L3, while letting secondary game workers spill to idle CCD1 cores
             * ONLY when all CCD0 cores are full. */
            if (idle_fast < 0 && cls <= CLASS_GAME_FG) {
                __u32 nr_onl = cfg->nr_online_cpus ? cfg->nr_online_cpus : 1;
                bool no_ccd0 = (p->nr_cpus_allowed < (int)nr_onl) &&
                    !task_has_online_in_mask(p, cfg->ccd0_mask, nr);
                if (cfg->ccd_game_isolate != 1 || !strict_vip || no_ccd0) {
                    idle_fast = pick_idle_esports(p, cfg, smask, nr, cur_cpu, check_smt, false, cls, strict_vip);
                    if (idle_fast >= 0 && !no_ccd0)
                        stat_inc(STAT_SPILL);
                }
            }
        } else if (!cfg->has_asymmetric && cfg->llc_count > 1) {
            __u32 nr_onl = cfg->nr_online_cpus ? cfg->nr_online_cpus : 1;
            bool vip_ccd0_ok = strict_vip && cfg->ccd0_mask &&
                (p->nr_cpus_allowed >= (int)nr_onl || task_has_online_in_mask(p, cfg->ccd0_mask, nr));
            __u64 same_llc = vip_ccd0_ok
                ? (cfg->ccd0_mask & cfg->fast_cpu_mask)
                : (cpu_llc_mask(prev_cpu, cfg->fast_cpu_mask) & cfg->fast_cpu_mask);
            idle_fast = pick_idle_esports(p, cfg, same_llc, nr, prev_cpu, check_smt, false, cls, strict_vip);
            if (idle_fast < 0) {
                __u64 other_llc = cfg->fast_cpu_mask & ~same_llc;
                if (other_llc)
                    idle_fast = pick_idle_esports(p, cfg, other_llc, nr, cur_cpu, check_smt, false, cls, strict_vip);
            }
        } else {
            idle_fast = pick_idle_esports(p, cfg, cfg->fast_cpu_mask, nr, prev_cpu, check_smt, false, cls, strict_vip);
            if (idle_fast < 0 && cfg->has_asymmetric && cfg->slow_cpu_mask &&
                ((cfg->game_elastic_spill && (cls == CLASS_GAME_FG || cls == CLASS_INTERACTIVE)) ||
                 (cls <= CLASS_GAME_FG &&
                  p->nr_cpus_allowed < (int)(cfg->nr_online_cpus ? cfg->nr_online_cpus : 1) &&
                  !task_has_online_in_mask(p, cfg->fast_cpu_mask, nr))))
                idle_fast = pick_idle_from_mask(p, cfg->slow_cpu_mask, nr, cur_cpu, false, false);
        }

        if (idle_fast >= 0 && idle_fast < NFUA_MAX_CPUS) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL_ON | (u64)idle_fast, slice, base_enq_flags | immed);
            scx_bpf_kick_cpu(idle_fast, SCX_KICK_IDLE);
            return;
        }
    }

    __u32 nr_online = (cfg && cfg->nr_online_cpus) ? cfg->nr_online_cpus : 1;
    bool is_pinned = (p->nr_cpus_allowed < (int)nr_online);

    bool use_slow_dsq = false;
    if (cfg && cfg->has_asymmetric && cfg->slow_cpu_mask != 0) {
        if (cls == CLASS_BATCH_BG || (cls == CLASS_INTERACTIVE && cfg->mode == MODE_BATTERY)) {
            if (!is_pinned || task_has_online_in_mask(p, cfg->slow_cpu_mask, nr))
                use_slow_dsq = true;
        } else if (is_pinned && cls <= CLASS_INTERACTIVE &&
                   !task_has_online_in_mask(p, cfg->fast_cpu_mask, nr) &&
                   task_has_online_in_mask(p, cfg->slow_cpu_mask, nr)) {
            /* Hybrid E-core VIP anti-stall: VIP/interactive tasks with no P-core allowed
             * route to DSQ_SLOW_DOMAIN so E-cores drain them immediately (vtime-credited
             * ahead of batch) without waiting for DSQ_FAST_DOMAIN >= nr_fast. */
            use_slow_dsq = true;
        }
    }

    /* Ensure CCD1+ batch tasks never stall waiting on an idle CCD1 CPU when CCD0 is isolated.
     * Never attach SCX_ENQ_IMMED to batch tasks or re-enqueued tasks. */
    if (!cpu_selected && !is_reenq && cfg && cls == CLASS_BATCH_BG && !use_slow_dsq && ccd_iso) {
        s32 idle_other = pick_idle_from_mask(p, cfg->ccd_other_mask, nr, prev_cpu, check_smt, false);
        if (idle_other >= 0 && idle_other < NFUA_MAX_CPUS) {
            stat_inc(STAT_LOCAL_FAST);
            scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL_ON | (u64)idle_other, slice, base_enq_flags);
            scx_bpf_kick_cpu(idle_other, SCX_KICK_IDLE);
            return;
        }
    }

    bool sep_batch = (cls == CLASS_BATCH_BG) && !use_slow_dsq &&
                     ((cfg && cfg->passive_smt_shield) ||
                      (ccd_iso_capable(cfg) && game_active));

    /* P0 Guard: never trap a CCD0-pinned batch task in DSQ_BATCH_DOMAIN! */
    if (sep_batch && ccd_iso_capable(cfg) && is_pinned &&
        !task_has_online_in_mask(p, cfg->ccd_other_mask, nr))
        sep_batch = false;

    __u64 target_dsq;
    if (use_slow_dsq) {
        target_dsq = DSQ_SLOW_DOMAIN;
    } else if (sep_batch) {
        target_dsq = DSQ_BATCH_DOMAIN;
    } else if (cfg && cfg->has_asymmetric && cls == CLASS_INTERACTIVE) {
        target_dsq = DSQ_INTER_DOMAIN;
    } else if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1 &&
               cls <= CLASS_GAME_FG && is_pinned && cfg->ccd0_mask &&
               !task_has_online_in_mask(p, cfg->ccd0_mask, nr)) {
        /* P0 Guard: VIP/Game task pinned strictly off CCD0 ALWAYS routes to DSQ_LLC_1
         * (even before strict isolation activates) so it can never be stranded in DSQ_FAST_DOMAIN. */
        target_dsq = DSQ_LLC_1;
    } else if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1 && ccd_iso &&
               cls == CLASS_GAME_FG && cfg->ccd_game_isolate == 1 &&
               !strict_vip) {
        /* Dedicated permanent FIFO queue for strict dual-CCD/X3D game workers (never mixes vtime!). */
        target_dsq = DSQ_WORKER_FIFO;
    } else if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1 && ccd_iso &&
               cls == CLASS_INTERACTIVE) {
        /* Pure DSQ_FAST_DOMAIN under ccd_iso: route Interactive to CCD1 (DSQ_LLC_1),
         * or DSQ_LLC_0 only if pinned strictly to CCD0, keeping DSQ_FAST_DOMAIN pure VIP! */
        if (is_pinned && !task_has_online_in_mask(p, cfg->ccd_other_mask, nr))
            target_dsq = DSQ_LLC_0;
        else
            target_dsq = DSQ_LLC_1;
    } else if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1 && !ccd_iso &&
               ((cls == CLASS_GAME_FG && !strict_vip) || cls >= CLASS_INTERACTIVE)) {
        /* Per-LLC sticky vtime queue: keeps game workers & interactive tasks L3-local inside
         * their own CCD while DSQ_FAST_DOMAIN stays pure strict-VIP! Respect cpuset pinning first. */
        if (is_pinned && cfg->ccd0_mask && !task_has_online_in_mask(p, cfg->ccd0_mask, nr))
            target_dsq = DSQ_LLC_1;
        else if (is_pinned && cfg->ccd_other_mask && !task_has_online_in_mask(p, cfg->ccd_other_mask, nr))
            target_dsq = DSQ_LLC_0;
        else
            target_dsq = (cpu_llc_id(prev_cpu) == 0) ? DSQ_LLC_0 : DSQ_LLC_1;
    } else {
        target_dsq = DSQ_FAST_DOMAIN;
    }

    /* Seed anti-starvation timestamps when a guarded queue transitions 0 -> 1 */
    if (target_dsq == DSQ_BATCH_DOMAIN && scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) == 0)
        g_drain.batch_last_drain_ns = now;
    if (target_dsq == DSQ_SLOW_DOMAIN && scx_bpf_dsq_nr_queued(DSQ_SLOW_DOMAIN) == 0)
        g_drain.slow_last_drain_ns = now;

    bool fifo = (target_dsq == DSQ_WORKER_FIFO);
    __u64 dispatch_v = 0;
    if (!fifo) {
        __u64 base = use_slow_dsq ? read_vtime(&slow_vtime) : read_vtime(&fast_vtime);
        __u64 v = tctx ? tctx->vtime : base;

        if (vtime_before(v, base - 4000000ULL))
            v = base - 4000000ULL;

        dispatch_v = v;

        switch (cls) {
        case CLASS_AUDIO_RT:
            if (!vtime_before(v, base + 4000000ULL))
                v = base + 4000000ULL;
            dispatch_v = v;
            if (bursty) {
                __u64 floor_v = base - 8000000ULL;
                __u64 credited = v - 8000000ULL;
                dispatch_v = vtime_before(credited, floor_v) ? floor_v : credited;
            }
            break;
        case CLASS_SHELL_WM:
            if (!vtime_before(v, base + 4000000ULL))
                v = base + 4000000ULL;
            dispatch_v = v;
            if (bursty) {
                __u64 floor_v = base - 5000000ULL;
                __u64 credited = v - 5000000ULL;
                dispatch_v = vtime_before(credited, floor_v) ? floor_v : credited;
            }
            break;
        case CLASS_GAME_FG:
            if (!vtime_before(v, base + 4000000ULL))
                v = base + 4000000ULL;
            dispatch_v = v;
            if (bursty) {
                __u64 floor_v = base - 3000000ULL;
                __u64 credited = v - 2500000ULL;
                dispatch_v = vtime_before(credited, floor_v) ? floor_v : credited;
            }
            break;
        case CLASS_BATCH_BG:
            if (vtime_before(v, base + 12000000ULL))
                v = base + 12000000ULL;
            if (!vtime_before(v, base + 24000000ULL))
                v = base + 24000000ULL;
            dispatch_v = v;
            break;
        default:
            if (!vtime_before(v, base + 8000000ULL))
                v = base + 8000000ULL;
            dispatch_v = v;
            if (sleep_sensitive) {
                __u64 floor_v = base - 2000000ULL;
                __u64 credited = v - 1500000ULL;
                dispatch_v = vtime_before(credited, floor_v) ? floor_v : credited;
            }
            break;
        }

        if (tctx)
            tctx->vtime = v;
    }
    /* CLASS_GAME_FG can ALWAYS preempt CLASS_BATCH_BG. Audio/WM (Xorg, its InputThread, nfua-wm)
     * preempt non-VIP game workers in EVERY mode, strict VIPs (game main/render) do so in packed
     * mode. Skip preempt IPIs on SCX_ENQ_REENQ bounces so immediate re-enqueues don't trigger
     * IPI storms. */
    bool can_preempt = !is_reenq && ((cls == CLASS_GAME_FG) ||
                       (bursty && (cls < CLASS_GAME_FG || (cls == CLASS_INTERACTIVE && sleep_sensitive))));
    s32 victim = -1;
    if (cfg && cfg->nr_cpus <= 64 && can_preempt) {
        bool vip_bit = cls == CLASS_AUDIO_RT || cls == CLASS_SHELL_WM ||
                       (strict_vip && ccd_iso && cfg->ccd_game_isolate == 1);
        __u8 vip_cls = cls | (vip_bit ? 0x80U : 0U);
        if (ccd_iso) {
            if (cls <= CLASS_GAME_FG) {
                victim = find_preempt_victim(p, cfg->ccd0_mask, nr, prev_cpu, vip_cls);
                if (victim < 0 && (cfg->ccd_game_isolate != 1 || !strict_vip))
                    victim = find_preempt_victim(p, cfg->ccd_other_mask, nr, cur_cpu, cls);
            } else {
                /* Interactive tasks on CCD1 must NEVER send preemption IPIs to CCD0! */
                victim = find_preempt_victim(p, cfg->ccd_other_mask, nr, prev_cpu, cls);
            }
        } else if (!cfg->has_asymmetric && cfg->llc_count > 1) {
            bool vip_ccd0_ok = strict_vip && cfg->ccd0_mask &&
                (!is_pinned || task_has_online_in_mask(p, cfg->ccd0_mask, nr));
            __u64 same_llc = vip_ccd0_ok
                ? (cfg->ccd0_mask & cfg->fast_cpu_mask)
                : (cpu_llc_mask(prev_cpu, cfg->fast_cpu_mask) & cfg->fast_cpu_mask);
            victim = find_preempt_victim(p, same_llc, nr, prev_cpu, vip_cls);
            if (victim < 0) {
                __u64 other_llc = cfg->fast_cpu_mask & ~same_llc;
                if (other_llc)
                    victim = find_preempt_victim(p, other_llc, nr, cur_cpu, cls);
            }
        } else {
            victim = find_preempt_victim(p, cfg->fast_cpu_mask, nr, prev_cpu, vip_cls);
            if (victim < 0 && cfg->has_asymmetric && cfg->slow_cpu_mask &&
                (cfg->game_elastic_spill || use_slow_dsq))
                victim = find_preempt_victim(p, cfg->slow_cpu_mask, nr, cur_cpu, cls);
        }
    }

    /* Targeted preemption for the latency VIPs: straight into the victim's local DSQ head with
     * SCX_ENQ_PREEMPT, so the waking thread is what that CPU runs next. A plain kick only ends
     * the victim's slice, after which its .dispatch may pick other work or skip the wakee's DSQ.
     * The victim was chosen from CPUs this task may run on that run batch/interactive work or a
     * non-VIP game worker. */
    if (victim >= 0 && victim < NFUA_MAX_CPUS &&
        (cls == CLASS_AUDIO_RT || cls == CLASS_SHELL_WM || (cls == CLASS_GAME_FG && strict_vip))) {
        stat_inc(STAT_PREEMPT);
        scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL_ON | (u64)victim, slice,
                           base_enq_flags | nfua_enum(enum scx_enq_flags, SCX_ENQ_PREEMPT));
        return;
    }

    if (fifo)
        scx_bpf_dsq_insert(p, DSQ_WORKER_FIFO, slice, base_enq_flags);
    else
        scx_bpf_dsq_insert_vtime(p, target_dsq, slice, dispatch_v, base_enq_flags);

    if (victim >= 0) {
        stat_inc(STAT_PREEMPT);
        scx_bpf_kick_cpu(victim, SCX_KICK_PREEMPT);
    }
}

/* Shared-DSQ consumption for one .dispatch; true when a task was moved to this CPU. */
static __always_inline bool dispatch_shared(s32 cpu, struct nfua_sched_cfg *cfg, __u64 now)
{
    /* 5ns fast-bail when all 7 domain DSQs are empty (covers 99.8% local-dispatch idle wakes!):
     * avoids g_game/g_batch cache lines and disp_seq churn! */
    __s32 q_fast = scx_bpf_dsq_nr_queued(DSQ_FAST_DOMAIN);
    __s32 q_inter = scx_bpf_dsq_nr_queued(DSQ_INTER_DOMAIN);
    __s32 q_slow = scx_bpf_dsq_nr_queued(DSQ_SLOW_DOMAIN);
    __s32 q_batch = scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN);
    __s32 q_l0 = scx_bpf_dsq_nr_queued(DSQ_LLC_0);
    __s32 q_l1 = scx_bpf_dsq_nr_queued(DSQ_LLC_1);
    __s32 q_wfifo = scx_bpf_dsq_nr_queued(DSQ_WORKER_FIFO);
    if ((q_fast | q_inter | q_slow | q_batch | q_l0 | q_l1 | q_wfifo) == 0)
        return false;

    /* Runnable-age floor before any queue policy (one CPU per 20 ms). */
    if (age_rescue(cpu, now))
        return true;

    bool fast = is_fast_cpu(cpu, cfg);
    bool game_active = game_is_active(now);
    bool ccd_iso = ccd_iso_for_class(cfg, CLASS_BATCH_BG, now);

    /* 0. Share-based 1-in-16 anti-starvation rotation across all 7 DSQs */
    if (antistarve_rotate(cpu, cfg, fast, ccd_iso, game_active, now))
        return true;

    if (fast) {
        if (q_batch > 0 && batch_dsq_starved(now) && scx_bpf_dsq_move_to_local(DSQ_BATCH_DOMAIN)) {
            note_batch_drain(now);
            return true;
        }

        /* 1. Foreground VIP (Audio/WM + Game main/render) always drains first on CCD0!
         *    In strict X3D mode (ccd_game_isolate == 1), CCD1 cores NEVER steal DSQ_FAST_DOMAIN. */
        bool strict_ccd1_no_steal = ccd_iso && cfg && cfg->ccd_game_isolate == 1 &&
                                    cpu_in_mask(cpu, cfg->ccd_other_mask);
        if (q_fast > 0 && !strict_ccd1_no_steal && scx_bpf_dsq_move_to_local(DSQ_FAST_DOMAIN))
            return true;

        /* 1b. Hybrid P+E Interactive queue (vtime) AND strict Dual-CCD/X3D worker queue (FIFO):
         *     Always drain DSQ_WORKER_FIFO if non-empty even after leaving strict isolation! */
        if (q_inter > 0 && scx_bpf_dsq_move_to_local(DSQ_INTER_DOMAIN))
            return true;
        if (q_wfifo > 0) {
            if (!strict_ccd1_no_steal) {
                if (scx_bpf_dsq_move_to_local(DSQ_WORKER_FIFO))
                    return true;
            } else if (scx_bpf_dsq_move_to_local(DSQ_WORKER_FIFO)) {
                stat_inc(STAT_SPILL);
                return true;
            }
        }

        /* 1c. Dual-CCD per-LLC sharded queues (own LLC first -> work-steal remote LLC ONLY when !ccd_iso or not CCD0!) */
        if (cfg && !cfg->has_asymmetric && cfg->llc_count > 1) {
            __u32 my_llc = cpu_llc_id(cpu);
            __u64 local_q = (my_llc == 0) ? DSQ_LLC_0 : DSQ_LLC_1;
            __u64 remote_q = (my_llc == 0) ? DSQ_LLC_1 : DSQ_LLC_0;
            if (scx_bpf_dsq_move_to_local(local_q))
                return true;
            if (!(ccd_iso && my_llc == 0) && scx_bpf_dsq_move_to_local(remote_q))
                return true;
        }

        /* 2. Separate DSQ_BATCH_DOMAIN */
        if (scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) > 0) {
            if (ccd_iso && cfg && cpu_in_mask(cpu, cfg->ccd0_mask))
                return false;

            if (passive_shield_active(cfg) && sibling_running_fg(cpu))
                return false;

            if (scx_bpf_dsq_move_to_local(DSQ_BATCH_DOMAIN)) {
                note_batch_drain(now);
                return true;
            }
        }

        /* 3. Hybrid P-core spill from DSQ_SLOW_DOMAIN:
         *    NEVER run background batch on P-cores while a game is active (preserves shared
         *    laptop TDP for P-cores + iGPU, while E-cores drain batch; 250ms hatch prevents stall). */
        bool allow_slow_on_p = !cfg || !cfg->has_asymmetric ||
                               (cfg->allow_batch_on_fast && !game_active) ||
                               slow_dsq_starved(now, STARVE_SLOW_P_NS);
        if (allow_slow_on_p && scx_bpf_dsq_nr_queued(DSQ_SLOW_DOMAIN) > 0) {
            if (scx_bpf_dsq_move_to_local(DSQ_SLOW_DOMAIN)) {
                note_slow_drain(now);
                stat_inc(STAT_SPILL);
                return true;
            }
        }
    } else {
        /* Hybrid E-core dispatch:
         * 0. Anti-starvation floor FIRST (guarantees DSQ_SLOW_DOMAIN never stalls!) */
        if (slow_dsq_starved(now, STARVE_SLOW_E_NS) &&
            scx_bpf_dsq_move_to_local(DSQ_SLOW_DOMAIN)) {
            note_slow_drain(now);
            return true;
        }

        /* 1. Drain overflow CLASS_INTERACTIVE cleanly (WITHOUT stealing Audio/WM/Game VIP!) */
        if (cfg && cfg->game_elastic_spill && scx_bpf_dsq_move_to_local(DSQ_INTER_DOMAIN)) {
            stat_inc(STAT_SPILL);
            return true;
        }

        /* 2. Elastic FG overflow BEFORE DSQ_SLOW_DOMAIN whenever P-cores are saturated
         *    (prevents >nr_fast game threads from waiting 82s behind bg-worker on E-cores!). */
        if (cfg && cfg->game_elastic_spill) {
            s32 nr_fast = (s32)(cfg->nr_fast_cpus ? cfg->nr_fast_cpus : 2);
            if (scx_bpf_dsq_nr_queued(DSQ_FAST_DOMAIN) >= nr_fast) {
                if (scx_bpf_dsq_move_to_local(DSQ_FAST_DOMAIN)) {
                    stat_inc(STAT_SPILL);
                    return true;
                }
            }
        }

        /* 3. Drain batch/background on E-cores at full speed. */
        if (scx_bpf_dsq_move_to_local(DSQ_SLOW_DOMAIN)) {
            note_slow_drain(now);
            return true;
        }
        if (scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) > 0 &&
            scx_bpf_dsq_move_to_local(DSQ_BATCH_DOMAIN)) {
            note_batch_drain(now);
            return true;
        }
    }
    return false;
}

void BPF_STRUCT_OPS(nfua_dispatch, s32 cpu, struct task_struct *prev)
{
    (void)ctx;
    struct nfua_sched_cfg *cfg = get_cfg();
    __u64 now = scx_bpf_now();
    /* This CPU is dispatching: its local DSQ drained, so its local-admission budget refills. */
    struct nfua_cpu_state *st = get_cpu_state(cpu);
    if (st && st->local_burst)
        st->local_burst = 0;
    /* dispatch_shared() also reports a task it moved to ANOTHER CPU (age floor, anti-starvation
     * rotation); only a task that landed here ends this dispatch. */
    if (dispatch_shared(cpu, cfg, now) && scx_bpf_dsq_nr_queued(SCX_DSQ_LOCAL) > 0)
        return;
    /* Nothing queued for this CPU: @prev (if still runnable) keeps it with its own slice. */
    refill_prev_slice(prev, cfg, now);
}

void BPF_STRUCT_OPS(nfua_running, struct task_struct *p)
{
    (void)ctx;
    struct nfua_sched_cfg *cfg = get_cfg();
    struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, NULL, 0);
    __u64 now = scx_bpf_now();
    s32 cpu = scx_bpf_task_cpu(p);
    __u8 cls = CLASS_INTERACTIVE;

    if (tctx) {
        tctx->last_run_ns = now;
        cls = tctx->cached_class ? tctx->cached_class : CLASS_INTERACTIVE;
        if (cls == CLASS_GAME_FG) {
            /* Zero global LOCK XADD atomics! Debounced timestamp latch writes ~8/s instead of 100k/s. */
            touch_game_latch(now);
        }
        /* Gate active_fg_cores atomic strictly behind passive_smt_shield (0 atomics by default!) */
        if (cfg && cfg->passive_smt_shield && is_fg_tier(cls) && !tctx->counted_fg) {
            tctx->counted_fg = 1;
            __sync_fetch_and_add(&active_fg_cores, 1);
        }
        /* Track active batch tasks (low frequency; enables instant game->batch preemption on CCD1). */
        if (cls == CLASS_BATCH_BG && !tctx->counted_batch) {
            tctx->counted_batch = 1;
            __s32 nb = __sync_add_and_fetch(&g_batch.active_tasks, 1);
            if (game_is_active(now) &&
                (nb >= 2 || (nb >= 1 && scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) > 0))) {
                if (now + 1000000000ULL > g_batch.ccd_iso_hold_until_ns)
                    g_batch.ccd_iso_hold_until_ns = now + 2000000000ULL;
            }
        }
    }

    struct nfua_cpu_state *st = get_cpu_state(cpu);
    if (st) {
        st->cur_class = cls;
        st->cur_is_worker = (cls == CLASS_GAME_FG && (!tctx || !tctx->cached_strict_vip)) ? 1 : 0;
    }

    /* cpuperf target (read by schedutil): the kernel starts every CPU at SCX_CPUPERF_ONE on
     * attach, i.e. a max-frequency floor. Reconcile each CPU on its first run: a VIP running
     * boosts it and the boost is held PERF_BOOST_HOLD_NS after the last VIP; otherwise (and
     * always in battery mode) the floor is dropped so the governor scales by utilisation.
     * Calls happen only on a state change: at most ~20/s per CPU. */
    if (st) {
        bool vip = cfg && cfg->mode != MODE_BATTERY && cls <= CLASS_GAME_FG;
        if (vip) {
            if (st->perf_state != PERF_BOOSTED) {
                scx_bpf_cpuperf_set(cpu, SCX_CPUPERF_ONE);
                st->perf_state = PERF_BOOSTED;
            }
            if (now + (PERF_BOOST_HOLD_NS >> 1) > st->boost_until_ns)
                st->boost_until_ns = now + PERF_BOOST_HOLD_NS;
        } else if (st->perf_state != PERF_LOW &&
                   (st->perf_state == PERF_UNKNOWN || now >= st->boost_until_ns ||
                    (cfg && cfg->mode == MODE_BATTERY))) {
            scx_bpf_cpuperf_set(cpu, 0);
            st->perf_state = PERF_LOW;
        }
    }
}

void BPF_STRUCT_OPS(nfua_stopping, struct task_struct *p, bool runnable)
{
    (void)ctx;
    struct nfua_sched_cfg *cfg = get_cfg();
    struct nfua_task_ctx *tctx = bpf_task_storage_get(&task_ctx_map, p, NULL, 0);
    s32 cpu_s = scx_bpf_task_cpu(p);
    __u64 now = scx_bpf_now();
    bool was_fg = false;

    struct nfua_cpu_state *st = get_cpu_state(cpu_s);
    if (st) {
        st->cur_class = CLASS_NONE;
        st->cur_is_worker = 0;
    }

    if (!tctx)
        return;

    if (tctx->counted_fg) {
        tctx->counted_fg = 0;
        was_fg = true;
        __sync_fetch_and_sub(&active_fg_cores, 1);
    }
    if (tctx->counted_batch) {
        tctx->counted_batch = 0;
        __sync_fetch_and_sub(&g_batch.active_tasks, 1);
    }

    if (was_fg && cfg && cfg->has_smt && cfg->passive_smt_shield) {
        s32 sib = cpu_sibling(cpu_s);
        if (sib >= 0 && cpu_is_online_safe(sib) &&
            scx_bpf_dsq_nr_queued(DSQ_BATCH_DOMAIN) > 0)
            scx_bpf_kick_cpu(sib, SCX_KICK_IDLE);
    }

    __u64 delta = now > tctx->last_run_ns ? (now - tctx->last_run_ns) : 0;
    if (delta > 50000000ULL)
        delta = 50000000ULL;

    tctx->burst_run_ns += delta;
    if (tctx->burst_run_ns > 50000000ULL)
        tctx->burst_run_ns = 50000000ULL;

    if (!runnable) {
        __u64 burst = tctx->burst_run_ns;
        if (tctx->ewma_run_ns == 0)
            tctx->ewma_run_ns = burst;
        else
            tctx->ewma_run_ns = (tctx->ewma_run_ns * 3ULL + burst) >> 2;
        tctx->burst_run_ns = 0;

        if (burst < 8000000ULL) {
            tctx->sleep_score += 2;
            if (tctx->sleep_score > 16)
                tctx->sleep_score = 16;
        } else if (tctx->sleep_score < 16) {
            tctx->sleep_score++;
        }
    } else {
        if (tctx->burst_run_ns > tctx->ewma_run_ns) {
            if (tctx->ewma_run_ns == 0)
                tctx->ewma_run_ns = tctx->burst_run_ns;
            else
                tctx->ewma_run_ns = (tctx->ewma_run_ns * 3ULL + tctx->burst_run_ns) >> 2;
        }
        if (tctx->sleep_score > 0)
            tctx->sleep_score--;
    }

    /* Scale vtime charge by CPU perf_cap on hybrid CPUs so E-core tasks aren't overcharged 2x */
    __u64 eff_delta = delta;
    if (cfg && cfg->has_asymmetric)
        eff_delta = (delta * (__u64)cpu_perf_cap(cpu_s)) >> 10;

    __u8 cls = tctx->cached_class ? tctx->cached_class : CLASS_INTERACTIVE;
    __u64 w = weight_for_class(cls, cfg, game_is_active(now));
    tctx->vtime += (eff_delta * 100ULL) / w;

    /* Per-CPU 100us batched global vtime flush (cuts cross-CCD LOCK XADD by ~95%!) */
    __u32 nr_div = (cfg && cfg->nr_online_cpus > 0) ? cfg->nr_online_cpus : 2;
    __u64 adv = eff_delta / nr_div;
    if (adv == 0 && eff_delta > 0)
        adv = 1;
    if (st) {
        st->fast_vtime_acc += adv;
        if (st->fast_vtime_acc >= VTIME_BATCH_NS) {
            __u64 flush = st->fast_vtime_acc;
            st->fast_vtime_acc = 0;
            __sync_fetch_and_add(&fast_vtime, flush);
        }
        if (cfg && cfg->has_asymmetric) {
            st->slow_vtime_acc += adv;
            if (st->slow_vtime_acc >= VTIME_BATCH_NS) {
                __u64 flush_s = st->slow_vtime_acc;
                st->slow_vtime_acc = 0;
                __sync_fetch_and_add(&slow_vtime, flush_s);
            }
        }
    } else {
        __sync_fetch_and_add(&fast_vtime, adv);
        if (cfg && cfg->has_asymmetric)
            __sync_fetch_and_add(&slow_vtime, adv);
    }
}

/* Pre-7.0 RT safety: rescue local DSQ tasks if an RT/DL task takes over this CPU */
void BPF_STRUCT_OPS(nfua_cpu_release, s32 cpu, struct scx_cpu_release_args *args)
{
    (void)ctx;
    (void)cpu;
    (void)args;
    scx_bpf_reenqueue_local();
}

void BPF_STRUCT_OPS(nfua_cpu_online, s32 cpu)
{
    (void)ctx;
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    if (ci)
        ci->is_online = 1;
    struct nfua_cpu_state *st = get_cpu_state(cpu);
    if (st)
        st->perf_state = PERF_UNKNOWN;
}

void BPF_STRUCT_OPS(nfua_cpu_offline, s32 cpu)
{
    (void)ctx;
    if (cpu < 0 || cpu >= NFUA_MAX_CPUS)
        return;
    __u32 idx = (__u32)cpu;
    struct nfua_cpu_info *ci = bpf_map_lookup_elem(&cpu_topo_map, &idx);
    if (ci)
        ci->is_online = 0;
    struct nfua_cpu_state *st = get_cpu_state(cpu);
    if (st)
        st->cur_class = CLASS_NONE;
}

s32 BPF_STRUCT_OPS_SLEEPABLE(nfua_init_task, struct task_struct *p, struct scx_init_task_args *args)
{
    (void)ctx;
    (void)args;
    struct nfua_task_ctx init = {
        .vtime = read_vtime(&fast_vtime),
        .sleep_score = 3,
        .cached_class = CLASS_NONE,
        .counted_fg = 0,
        .counted_batch = 0,
    };
    bpf_task_storage_get(&task_ctx_map, p, &init, BPF_LOCAL_STORAGE_GET_F_CREATE);
    return 0;
}

void BPF_STRUCT_OPS(nfua_exit_task, struct task_struct *p, struct scx_exit_task_args *args)
{
    (void)ctx;
    (void)args;
    __u32 tid = (__u32)p->pid;
    bpf_map_delete_elem(&tid_class_map, &tid);
    /* Do NOT delete tgid_class_map / auto_game_tgid_map on main-thread pthread_exit() while
     * sibling worker threads remain alive; userspace prune_dead_map_entries reaps dead TGIDs. */
}

s32 BPF_STRUCT_OPS_SLEEPABLE(nfua_init)
{
    (void)ctx;
    s32 err;
    err = scx_bpf_create_dsq(DSQ_FAST_DOMAIN, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_INTER_DOMAIN, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_SLOW_DOMAIN, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_BATCH_DOMAIN, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_LLC_0, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_LLC_1, -1);
    if (err)
        return err;
    err = scx_bpf_create_dsq(DSQ_WORKER_FIFO, -1);
    return err;
}

void BPF_STRUCT_OPS(nfua_exit, struct scx_exit_info *ei)
{
    (void)ctx;
    struct nfua_exit_event *e = bpf_ringbuf_reserve(&exit_events, sizeof(*e), 0);
    if (!e)
        return;
    e->kind = (__s32)ei->kind;
    e->pad = 0;
    e->exit_code = ei->exit_code;
    e->reason[0] = 0;
    e->msg[0] = 0;
    if (ei->reason)
        bpf_probe_read_kernel_str(e->reason, sizeof(e->reason), ei->reason);
    if (ei->msg)
        bpf_probe_read_kernel_str(e->msg, sizeof(e->msg), ei->msg);
    bpf_ringbuf_submit(e, BPF_RB_FORCE_WAKEUP);
}

SEC(".struct_ops.link")
struct sched_ext_ops nfua_ops = {
    .select_cpu  = (void *)nfua_select_cpu,
    .enqueue     = (void *)nfua_enqueue,
    .dispatch    = (void *)nfua_dispatch,
    .running     = (void *)nfua_running,
    .stopping    = (void *)nfua_stopping,
    .cpu_release = (void *)nfua_cpu_release,
    .cpu_online  = (void *)nfua_cpu_online,
    .cpu_offline = (void *)nfua_cpu_offline,
    .init_task   = (void *)nfua_init_task,
    .exit_task   = (void *)nfua_exit_task,
    .init        = (void *)nfua_init,
    .exit        = (void *)nfua_exit,
    /* ENQ_MIGRATION_DISABLED: without it the kernel puts a migration-disabled task straight into
     * its local DSQ with a fresh 20 ms SCX_SLICE_DFL. On 7.0 the task preempted by an RT thread
     * looks migration-disabled inside cpu_release (the BPF prolog's own migrate_disable), so
     * every RT wakeup restarted its 20 ms slice at the front of the local DSQ: it held the CPU
     * and every other task pinned there hit the 15 s watchdog.
     *
     * ENQ_EXITING: without it every exiting task goes straight to its local DSQ with that same
     * 20 ms SCX_SLICE_DFL; .enqueue gives it a short slice instead (it needs no pid lookup).
     * Keep-last needs no flag: .dispatch refills @prev with its class slice when nothing else
     * is queued, so it keeps the CPU without a trip through the idle task.
     * (SCX_OPS_ENQ_LAST would ignore that refill, pick idle, and requeue @prev every slice.) */
    .flags       = SCX_OPS_KEEP_BUILTIN_IDLE | SCX_OPS_ENQ_MIGRATION_DISABLED | SCX_OPS_ENQ_EXITING,
    .timeout_ms  = 15000,
    .name        = "nfua_sched",
};
