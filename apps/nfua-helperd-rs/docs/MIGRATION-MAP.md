# nfua-helperd migration map

One binary (`nfua-helperd`) is to replace the 13 separate root helpers. This file lists every
helper, its exact wire contract, and what is still missing.

**Status: 13 of 13 services are implemented and registered** (`nfua-helperd --list-services`). One
contract method is not: `Install1.InstallResolve` (wave 3 below). The command modes of the old helpers
(boot steps, timers, package manager hook) are not part of this binary either; they are listed under
"Not part of this binary". Nothing here has run on a live system.

The contracts were taken from the introspection data and the polkit action constants of the
current helpers. In every helper the bus name and the interface are the same text, the object path
is the same with slashes, and errors are named `<interface>.Error.<Kind>`.

| # | Bus name | Polkit actions (`io.github.nfuaos.` +) | Status |
|---|---|---|---|
| 1 | `io.github.nfuaos.Firewall1` | `firewall.read`, `firewall.change`, `firewall.switch` | Done (wave 3) |
| 2 | `io.github.nfuaos.SysProp1` | `sysprop.read`, `.system-env`, `.system-env-risky`, `.boot`, `.hostname`, `.hostname-tidy`, `.restore`, `.probe`, `.mitigations` | Done (mitigations: wave 2) |
| 3 | `io.github.nfuaos.DevMgr1` | `devmgr.read`, `devmgr.change` | Done (driver switch: wave 3) |
| 4 | `io.github.nfuaos.Install1` | `install.refresh`, `install.change`, `install.auto` | Wave 3, all but `InstallResolve` |
| 5 | `io.github.nfuaos.Restore1` | `restore.create`, `restore.delete`, `restore.configure`, `restore.restore` | Wave 2, the bus service done (below) |
| 6 | `io.github.nfuaos.Accounts1` | `accounts.groups`, `accounts.admin-groups`, `accounts.user-flags`, `accounts.keep-files` | Wave 2, done |
| 7 | `io.github.nfuaos.Sharing1` | `sharing.read`, `sharing.sessions`, `sharing.change`, `sharing.password` | Wave 2, done |
| 8 | `io.github.nfuaos.DiskMgmt1` | `diskmgmt.read`, `diskmgmt.ntfs-driver`, `diskmgmt.fstab` | Wave 3, done |
| 9 | `io.github.nfuaos.Cleanup1` | `cleanup.clean` | Wave 2, done |
| 10 | `io.github.nfuaos.HwSetup1` | `hwsetup.regdomain` | Wave 3, done |
| 11 | `io.github.nfuaos.Gpu1` | `gpu.set-power-limit` | Wave 3, done |
| 12 | `io.github.nfuaos.ChargeLimit1` | `chargelimit.set-limit` | Wave 3, done |
| 13 | `io.github.nfuaos.Locale1` | `locale.add` | Wave 3, done |

## Milestone 1

`in -> out` are D-Bus signatures. All three services emit `Changed(s what)` after a change.

### Firewall1

| Method | in -> out | Action |
|---|---|---|
| `GetState`, `GetRuleset`, `ExportPolicy` | `-> s` | read |
| `GetFileSharing` / `GetVpnKillSwitch` | `-> b` / `-> s` (JSON) | read |
| `AddRule` / `UpdateRule` | `a{sv} -> s` / `s a{sv} -> s` | change |
| `SetRulesEnabled` / `DeleteRules` | `as b ->` / `as ->` | change |
| `SetAllowedApp` | `s b b ->` | change |
| `SetNetworkCategory`, `UpdateAppProfile` | `s s ->` | change |
| `SetFileSharing` / `SetLogging` | `b ->` / `s ->` | change |
| `SetEnabled` | `b aa{sv} ->` | switch |
| `SetBlockAll` | `s b ->` | switch |
| `SetVpnKillSwitch` | `b a{sv} ->` | switch |
| `RestoreDefaults` / `ImportPolicy` | `-> s` / `s -> s` | switch |

Since wave 3 the service works on the old helper's own record (`/var/lib/nfua-firewall/state.json`, same
format), so rules for one network type, several addresses, switched-off rules, the kill switch and "block
all" of the old helper go on working. The limits of milestone 1 are gone.

Differences: every change is all or nothing (byte copies of `ufw`'s files and the record come back);
a record that cannot be read refuses the change instead of starting empty; the kill switch refuses
unknown options and a server that means "any address"; a reset also keeps byte copies.

### SysProp1

| Method | in -> out | Action | State |
|---|---|---|---|
| `GetBootEntries` | `-> s` (JSON) | read | done |
| `PreviewBootSettings` | `a{sv} -> s` | read | done |
| `SetBootSettings` | `a{sv} -> s` | boot | done (`default`, `menu`, `timeout`, `recordfail_timeout`, `os_prober`, `base`) |
| `SetSystemEnvironment` | `a{ss} as as s -> s` | system-env, or system-env-risky unless every name is on the plain list | done |
| `SetComputerName` | `s s -> s` | hostname | done |
| `TidyHosts` | `-> b` | hostname-tidy | done |
| `ProbeOtherSystems` | `-> s` | probe | done |
| `ListBackups` | `-> s` | read | done |
| `RestoreBackup` | `s s -> s` | restore | done (only backups made by this helper) |
| `GetMitigations` / `SetMitigations` | `-> s` / `b s -> s` | read / mitigations | done (wave 2, below) |

### DevMgr1

| Method | in -> out | Action | State |
|---|---|---|---|
| `GetState` | `-> s` (JSON) | read | done |
| `SetDeviceEnabled` | `s b a{sv} -> s` | change | done (`name`, `revert_after`, `unmount_network`) |
| `KeepChange` / `RevertNow` | `s ->` | none: token and same user | done |
| `ApplyDriverSwitch` | `s a{sv} -> s` | change | done (`hybrid`, `devpath`; wave 3) |

### Names that are not in the old contract

These exist only here. No current client calls them.

| Service | Method | Meaning |
|---|---|---|
| Firewall1 | `GetStatus`, `Reset` | same as `GetState`, `RestoreDefaults` |
| Firewall1 | `DeleteRule(s)` | `DeleteRules` with one id |
| Firewall1 | `SetDefaults(s incoming, s outgoing, s routed)` | new; `allow`, `deny`, `reject` or empty; action `firewall.switch` |
| SysProp1 | `SetHostname`, `SetGrub`, `SetSystemEnv` | same as `SetComputerName`, `SetBootSettings`, `SetSystemEnvironment` |
| SysProp1 | `SetKexecDisabled(b) -> s` | new; action `sysprop.boot` |
| DevMgr1 | `SetEnabled`, `RevertPending` | same as `SetDeviceEnabled`, `RevertNow` |

### Error kinds

Install1 also uses its old `PlanChanged`: the message is JSON with the new plan. Restore1 also uses its old `Cancelled`, `NoSpace`, `NotFound`, `Damaged`, `ProtectionOff`,
`Refused` and `Busy`.

`Invalid`, `NotAuthorized`, `Dismissed`, `AutomationSession` and `Failed` are the names the clients
match. `Blocked`, `NeedsConfirmation`, `Changed`, `Busy` and `NotSupported` are new here: the
clients show their text as it is. Wrong signatures and unknown methods give the standard
`org.freedesktop.DBus.Error.*` errors.

## Before a cutover

No live system uses this binary yet. One service at a time, each needs:

1. **Compare the JSON on a live system.** The field names come from what the clients parse, not
   from the output of the old helpers. The same goes for error kinds that only the old helpers use.
2. **Automation markers.** The helper reads `/usr/share/nfua/automation.txt`, then the copy of the
   installed common library. The name of a variable counts, whatever its value: an empty one is a marker
   too, as in the old helpers. Without a usable list it takes the one compiled in from
   `data/automation.txt`; keep that file equal to the library's. The brand check reports its marker
   names until the check's allow list has an entry for the file.
3. **Activation.** `Exec=<libexec>/nfua-helperd --service <name>` in the existing `.service` file.
   The bus policy and polkit action files stay as they are.
4. **Firewall1**: the old helper must have run once under its present name. At its start it copies the
   state folder of its earlier name and renames old application profiles (`--rename-apps`); this
   binary does neither. Old profile names that must stay local are known from `data/distribution.txt`.
5. **DevMgr1**: enable every disabled device with the old helper first. A record written by it is
   never overwritten: changes are refused until it is empty. The old udev rules must be gone too.
   Devices on the `hid` bus get a new path at every connection, so there a disable may not last
   over a restart.
6. **SysProp1**: backups of the old helper have other names and are not offered.
7. **Device changes were only run against a fake `/sys`.** The udev rules pass `udevadm verify`;
   their effect at a real start has not been tried.

8. **Restore1's command modes are in this binary** (Beta 3.2): `--restore-boot` (the boot step that
   carries a restore out), `--restore-scheduled` (the timer) and `--restore-apt-hook` (the package
   manager hook) work on the same files, formats and job lock; units in `data/restore/`. Only the
   old console menu (`--console`, `--list`, `--restore ID`) has no counterpart yet. The btrfs swap
   and the copy restore were only run against a fake root with a scripted runner.
9. **Accounts1, Sharing1, Cleanup1**: the old plain-text `changes.log` is continued with JSON lines.
10. **The real programs were never run.** All tests use a fake root and a scripted runner, so
    `SystemRunner`'s standard input, inherited files, streamed output and cancelling, and the real
    `rsync`, `btrfs`, `gpasswd`, `smbpasswd` and `apt-get` calls, need a trial in a virtual machine.

## Wave 2

Signatures, actions and JSON fields are those of the old helpers. Checks of the request itself now
come before the password prompt instead of after it.

### SysProp1: mitigations

`SetMitigations(b enabled, s base)` writes or removes
`/etc/default/grub.d/60-nfua-mitigations.cfg`, runs `update-grub` and checks that the new menu has
the setting. On a problem the old file (or link) and the old `grub.cfg` come back byte for byte.
`base` is `absent`, `symlink` or the hash of the file. Backups: `/var/backups/nfua-sysprop` (0700).
`output` in the result is always empty.

### Accounts1

| Method | in -> out | Action |
|---|---|---|
| `GetDescriptions` | `-> s` | none |
| `CreateGroup`, `DeleteGroup`, `RenameGroup` | `s s ->`, `s ->`, `s s ->` | `groups`; `admin-groups` for a privileged group name |
| `SetMembers` | `s as as ->` | the same |
| `SetDescription` | `s s s ->` | `groups` for a group, else `user-flags` |
| `ExpirePassword` | `s b ->` | `user-flags` |
| `KeepFiles` | `s s -> s` | `keep-files` |

Signal: `Changed(s)`. Property: `Version` (`s`, read).

The contract has no method that deletes, renames or disables an account: the windows do that through
the system's account service, so this helper cannot guard it. Hard blocks here (error `Invalid`, as
before): no expired password for the caller's own account (compared by uid), the automatic sign-in
account or the only administrator; the last administrator who can sign in stays one; built-in,
primary and personal groups stay.

Differences: an unreadable account database refuses the change; accounts with `*` as password do not
count as administrators; a half-done `SetMembers` is taken back; a name that is both added and
removed is refused; a renamed group keeps its description.

### Sharing1

| Method | in -> out | Action |
|---|---|---|
| `GetState` | `-> s json` | `read` |
| `GetSessions` | `-> s json` | `sessions` (prompt, logged) |
| `SetFileSharing`, `SetDiscovery`, `SetPasswordProtected` | `b on ->` | `change` |
| `SetPassword` | `s password ->` | `password`, only the caller's own |

Signal: `Changed(s what)`. The password goes to `smbpasswd` on standard input and never into the log.
User shares themselves are made by the user's own session, not by this helper.

New: `SetFileSharing(true)` is refused unless the sharing settings limit access to private networks
and the file server reads them.

### Restore1

| Method | in -> out | Action |
|---|---|---|
| `GetInfo` | `-> s info` | none |
| `Create` | `s request -> s result` | `create` |
| `Delete` | `s request -> s result` | `delete` |
| `Pin`, `Configure` | `s request -> s result` | `configure` |
| `Restore` | `s request -> s result` | `restore`; schedules only |
| `CancelRestore` | `s token -> b cancelled` | `restore` |
| `Cancel` | `s token -> b stopping` | none: own `Create`, or uid 0 |

Signal: `Progress(s token, s phase, d percent, s text)`; no `Changed`. There is no list method:
clients read `/var/lib/nfua-restore/points`. The copies are in `snapshots` (0700; a link or a foreign
owner refuses the job).

Differences: a point that is scheduled to be restored is never pruned; `Restore` is refused when the
boot step is not installed, or while an interrupted restore waits; `Create` does not rebuild a lost
index entry.

### Cleanup1

| Method | in -> out | Action |
|---|---|---|
| `GetInfo` | `-> s info` | none |
| `Authorize` | `-> b ok` | `clean` (`false` = not given, error `Dismissed` = prompt closed) |
| `Clean` | `s category, s options -> s result` | `clean` |

No signals. Files are removed only below `/var/crash` and `/var/lib/systemd/coredump`; downloads,
journal, snap, Flatpak and kernel packages go through their own programs. A kernel purge is simulated
first and stops when anything else would be removed or installed. Extra driver module packages are
recognised by form, not by vendor, so a kernel version may list more of its own packages than before.

## Wave 3

### Install1

| Method | in -> out | Action |
|---|---|---|
| `GetInfo` | `-> s info` | none |
| `Run` | `s request -> s result` | `refresh` for the operation "refresh", else `change` |
| `Undo`, `Clean`, `Language` | `s request -> s result` | `change` |
| `SetAuto` | `s request -> s result` | `auto` |
| `Cancel` | `s token -> b stopped` | none: own job, or uid 0 |
| `Answer` | `s token, s qid, s answers -> b taken` | none: own job |
| `InstallResolve` | `s request -> s result` | **not supported** |

Signals: `Question(s token, s qid, s questions)`, `Progress(s token, s phase, d percent, s text)`,
`Output(s token, s line)`, `Step(s token, s phase, s package, d percent, s text)`.

Operations of `Run`: `refresh`, `install`, `remove`, `purge`, `update`, `update-all`, `full-upgrade`,
`deb`, `autoremove`, `reinstall`, `change`.

* **Package files**: opened with the file rights of the caller (user id, group and sign-in groups of that
  thread only) through `openat2`, with no link anywhere on the path; a regular file of at most 4 GiB; copied
  into `/var/lib/nfua-install/staging` (0700) while it is hashed. Only a copy with the sha256 the user
  saw is installed, and it is removed afterwards. Needs Linux 5.6.
* **Plans**: simulated again as root after the password. A simulation line about a change that is not
  understood is an error (the old helper skipped it).
* **A running job** has no time limit and is never killed. `Cancel` sends SIGINT, and only until the
  package manager reports the first changed package.
* **`InstallResolve`** runs one vendor's downloaded installer as root and edits its files. It answers
  `NotSupported` before any prompt: the set of programs this helper may start is closed. `GetInfo` therefore
  reports version 1.2 and does not list it. Decide before the cutover: drop it, or keep the old helper for it.
* **Other differences**: package names that end in `-` are refused (the package manager reads them as
  "remove"); a failed `SetAuto` puts the settings back; `SetAuto` keeps no job slot, as before. After an
  update of this binary the running one goes on until its idle exit.

Data the code does not spell out (archive servers, packages that need 32-bit support) is in
`data/distribution.txt`, compiled in.

### DiskMgmt1

| Method | in -> out | Action |
|---|---|---|
| `ProbeNtfs` | `s device -> s state` | `read` |
| `GetNtfsDriver` | `-> s state` | `read` |
| `SetNtfsDriver` | `s driver, s base -> s result` | `ntfs-driver` |
| `GetFstabAutomount` | `s uuid -> s state` | `read` |
| `SetFstabAutomount` | `s uuid, s mountpoint, b enabled, s base -> s result` | `fstab` |

Signal: `Changed(s what)`.

The contract has no method that formats, deletes or mounts: the window does that through udisks, so this
helper cannot guard it. What it guards is `/etc/fstab`, in three tiers (`tier` in the state, new):

| Tier | Volumes | Rule |
|---|---|---|
| `system` | on a drive that holds `/`, the boot folders, the ESP in use or active swap | hard block (`Blocked`, before the prompt and again after it) |
| `bootable` | on another drive with an ESP | allowed; the window shows the red warning |
| `data` | everything else (`absent` = not connected) | allowed |

Differences: the old helper blocked only the system's own partitions, this one the whole drive; a line it
wrote for a data partition there can still be removed. The refusal is `Blocked`, not `Invalid`. The NTFS
reader runs in the helper itself (32 MiB and 5 s limits) instead of a child process, so a drive that hangs
in one read holds that request until the kernel gives up.

### HwSetup1, Gpu1, ChargeLimit1, Locale1

Each has `GetInfo -> s info` (no polkit) and one change; ChargeLimit1 also carries the Settings
Laptop page (`GetLaptopInfo` plus four changes under the same action, so an upgrade needs no new
polkit or D-Bus file). No signals.

| Service | Method | in -> out | Action |
|---|---|---|---|
| HwSetup1 | `SetRegdomain` | `s country -> s result` | `hwsetup.regdomain` |
| Gpu1 | `SetPowerLimit` | `u watts -> s result` | `gpu.set-power-limit` |
| Gpu1 | `SetClockPolicy` | `s mode, u vram_floor_mhz, u core_cap_mhz, b persist -> s result` | `gpu.set-power-limit` |
| Gpu1 | `ApplyPowerPlan` | `s plan -> s result` | none (open: only `power-saver`, `balanced`, `performance`, `max-performance`, each within the card's own clocks) |
| Gpu1 | `GetCpuClockInfo` | `-> s info` | none (open, like `GetInfo`) |
| Gpu1 | `SetCpuClockPolicy` | `s mode, u min_floor_mhz, u max_cap_mhz, s governor, s epp, b turbo_on, b persist -> s result` | `gpu.set-power-limit` |
| Gpu1 | `ApplyCpuPowerPlan` | `s plan -> s result` | none (open: the four plans only, each within the processor's own range) |
| Gpu1 | `ApplyDisplayXorg` | `s spec_json -> s result` | `gpu.set-power-limit` |
| Gpu1 | `ClearDisplayXorg` | `-> s result` | `gpu.set-power-limit` |
| ChargeLimit1 | `SetChargeLimit` | `u percent -> s result` | `chargelimit.set-limit` |
| ChargeLimit1 | `GetLaptopInfo` | `-> s info` | none (open, like `GetInfo`) |
| ChargeLimit1 | `SetCpuPowerUnlock` | `b enabled -> s result` | `chargelimit.set-limit` |
| ChargeLimit1 | `SetFanProfile` | `s mode -> s result` | `chargelimit.set-limit` |
| ChargeLimit1 | `SetIntelPsrFix` | `b disabled -> s result` | `chargelimit.set-limit` |
| ChargeLimit1 | `SetLaptopExtra` | `s key, b enabled -> s result` | `chargelimit.set-limit` |
| Locale1 | `AddLocale` | `s name -> s result` | `locale.add` |

The values are checked against the hardware before the prompt; Gpu1 checks again after it. Gpu1,
ChargeLimit1 and Locale1 share the state folder `/var/lib/nfua-settings` and therefore one `changes.log`
(the old helpers had one log each; HwSetup1 wrote `regdomain-changes.log`). `AddLocale` of a format that is
already there answers without a prompt.

Gpu1 clock policy (new in 1.3, no old helper): `GetInfo` adds `telemetry` and `clocks`. Modes `stock`,
`snappy` (memory clock floor = the card's own memory clock closest to 48 %..55 % of its highest), `max` and
`custom` are kept in `/etc/nfua/gpu-clocks.json`; with `persist` the unit `nfua-gpu-clocks.service`
(`ConditionACPower=true`) runs `nfua-helperd --gpu-boot-apply` at boot (no file = the snappy floor). Power
plans skip a `custom` policy (`follow_power_plan: false`), use stock clocks on battery power, and set the
AMD driver's `power_dpm_force_performance_level` when there is no NVIDIA card.

Gpu1 hybrid and integrated graphics: Intel `i915` (`gt_min_freq_mhz`) and `xe`
(`device/tileN/gtN/freq0/min_freq`) get a GT clock floor per plan (battery or power-saver = RPn, balanced =
50 %, performance = 70 % of RPn..RP0, max-performance = RP0; never above the current upper limit). On a
laptop whose NVIDIA cards all sleep in runtime D3 (`power/runtime_status` = `suspended`), `ApplyPowerPlan`
and `--gpu-boot-apply` never start `nvidia-smi` (it would wake the card) and reply
`nvidia_rtd3_suspended: true`. Next to an NVIDIA card the AMD / Intel part is reported under `integrated`.
The boot job also sets the AMD level and the Intel floor of the kept plan, and exits 0 without any of these
graphics; `nfua-gpu-clocks.service` now only needs `/sys/class/drm` (no NVIDIA-only conditions).

Gpu1 processor clocks (new in 1.4, no old helper; sysfs cpufreq only, any AMD or Intel processor):
`GetCpuClockInfo` (open) reports the driver, the hardware and current range, governor, energy preference
(EPP), turbo (`intel_pstate/no_turbo`, else `cpufreq/boost`), `form_factor` (`desktop` / `laptop`: a
battery of the computer itself, never a `scope=Device` mouse or keyboard battery, else a portable SMBIOS
chassis type) and `on_battery`; without cpufreq (a clock fixed in the firmware) it answers
`available: false` with a note and the `/proc/cpuinfo` clock. `SetCpuClockPolicy` (`gpu.set-power-limit`)
takes a plan mode (its preset) or `custom` (min / max MHz within the processor's range, `0` = its own
limit; governor and EPP from the kernel's lists, empty = unchanged); `ApplyCpuPowerPlan` (open, the four
plans only) writes a fixed preset for desktop / laptop on AC or a laptop on battery, skips without cpufreq
(`no_cpufreq`) or under a custom policy (`custom_override_active`). The policy is kept in
`/etc/nfua/cpu-clocks.json`; with `persist` the separate unit `nfua-cpu-clocks.service`
(`ConditionPathExists=/sys/devices/system/cpu/cpu0/cpufreq`, `ConditionACPower=true`) runs
`nfua-helperd --cpu-boot-apply` (no file = the balanced preset), so processors without an NVIDIA card
keep their policy too. `GetInfo` `clocks` also gains `form_factor`.

## New services (no old helper)

### Memory1

`io.github.nfuaos.Memory1` (`--service memory`), for Task Manager's "Free RAM". Its bus, activation and
polkit files are in `data/memory/`.

| Method | Signature | Access |
|---|---|---|
| `GetInfo` | `-> s` | open: `version`, `available_kb`, `cooldown_secs` |
| `ReclaimMemory` | `-> s` | `memory.reclaim` (automation gate, prompt, audit log) |

`ReclaimMemory` reads `MemAvailable`, calls `sync()`, writes `3` to `/proc/sys/vm/drop_caches` and `1`
to `/proc/sys/vm/compact_memory` (a kernel without it is noted once and skipped), reads `MemAvailable`
again and answers `{"before_kb", "after_kb", "freed_kb", "compacted", "compact_skipped"}` (`freed_kb`
never below 0). While a game runs (`/run/nfua-sched-pub/state` has `mode=esports`, a non-empty
`game_pids=`, or `games=` above 0), compaction is left out, `compact_skipped` is `true` and a `status`
text says why. One request runs at a time: another one, while the first is open (prompt included), gets
`Busy` at once. A request within 10 s after the last one finished is refused with `Busy` too. Both
refusals come before the prompt. No signals.

## Not part of this binary

These modes of the old helpers have no bus interface. The old package's helper (or a later wave) must stay
installed for them; they use the same files, formats and locks.

| Service | Mode | Started by |
|---|---|---|
| Restore1 | console menu only (`--boot`, timer and package manager hook: `nfua-helperd --restore-boot / --restore-scheduled / --restore-apt-hook`) | recovery console |
| Install1 | `--auto-run`, `--notify-check` | `nfua-update.timer` (switched by `SetAuto`) |
| ChargeLimit1 | `--boot` (sets the kept limit again) | `nfua-settings-charge-limit.service` |
| DevMgr1 | `--boot-apply` | udev rules of the old helper only; this binary's rules need no program |
| Firewall1 | `--rename-apps`, copy of the old state folder | installer, old helper's start |
