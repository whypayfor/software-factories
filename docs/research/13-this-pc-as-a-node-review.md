# 13: Review of running a node on a Windows PC

Research date: 2026-12-23. Read against revision `9b130ab`. This reviews [report 11](11-desktop-app-local-node.md), written two days earlier at `3d63db8`, and checks its claims against the current code and against primary sources.

I had no Windows machine. Nothing here was run on Windows and no virtual machine was started. WSL behaviour comes from Microsoft's documentation and from the WSL source at tag [`3.0.5`](https://github.com/microsoft/WSL/tree/3.0.5), the newest stable release. Kernel facts come from the config at tag [`linux-msft-wsl-6.18.68.2`](https://github.com/microsoft/WSL2-Linux-Kernel/blob/linux-msft-wsl-6.18.68.2/arch/x86/configs/config-wsl). Anything I could not confirm is marked **not verified**.

## Verdict

**Go, if two gates pass.**

1. The probe (`scripts/probe-wsl-node.ps1`) says READY on the owner's PC.
2. Our real `sf-node` runs one session there, by hand, before any desktop work starts (issue 5 below).

The design in report 11 is right: a dedicated WSL 2 distribution running the Linux node and Firecracker unchanged. Three things change the plan:

- **The server half already exists.** Personal pools, join tokens, placement and the instance switch shipped in #352. What is missing is the payload, the desktop part, and three server fixes.
- **A sleeping PC loses work today.** After about 90 seconds offline the server marks every computer on the node failed. When the PC returns, the server tells the node to delete them, including persistent ones. This must be fixed before anyone uses their PC as the default node.
- **"Always available" is not possible.** The node can be available while the PC is on, awake and signed in. A laptop with its lid closed is offline. The existing fallback to shared nodes covers new work only.

## What report 11 says that no longer holds

| Report 11 | Now |
|---|---|
| Every node serves its whole pool; a personal node needs new schema, tokens and an admin switch | Built. A personal pool has `pools.owner_user_id` (`crates/sf-db/migrations/0030_personal_nodes.sql:2`); routes are in `crates/sf-server/src/http/routes.rs:42-53`. `nodes.pool_id` stayed required and there is no `nodes.owner_user_id` |
| The scheduler ignores who created a computer | `place_computer` prefers the owner's node and falls back (`crates/sf-server/src/control/placement.rs:57`) |
| Personal nodes should be off by default | They shipped **on** by default (`0030_personal_nodes.sql:10`) |
| Only ephemeral, non-goal computers are eligible | Not enforced. Private goals run as their creator (`crates/sf-server/src/goals/start.rs:435`), so their persistent shared computer goes to the personal node |
| A host reboot loses every computer | Disks are kept. A changed boot id gives `Crashed`, not removal (`crates/sf-firecracker/src/record.rs:259`), and the server boots the computer again if the node is back within the grace period. `docs/architecture.md` line 127 still says otherwise |
| WSL's vsock modules are needed | They are not. See question 1 |
| systemd in WSL would let `sf-node` run as a service | A service does not keep WSL alive ([Microsoft](https://learn.microsoft.com/en-us/windows/wsl/systemd)). See question 2 |
| The guest cannot reach the home network | True for private addresses. Not true for home devices with public IPv6 addresses. See question 5 |
| The WSL kernel is 6.6 | WSL 3.0.5 ships 6.18.58.1. Firecracker supports 6.18 hosts from 1.16 ([kernel policy](https://github.com/firecracker-microvm/firecracker/blob/main/docs/kernel-policy.md)); we use 1.18.0 |

I corrected these lines in report 11, except its advice on the default.

## Question 1: Does WSL have what our backend uses?

Yes, on paper. No kernel change is needed.

| Our code needs | Where | Stock WSL kernel |
|---|---|---|
| `/dev/kvm`, read and write, through Firecracker | `crates/sf-firecracker/src/vm.rs:49` | `CONFIG_KVM=m`, `KVM_INTEL=m`, `KVM_AMD=m`. **Not loaded by default** |
| The 14 KVM capabilities Firecracker checks | [`kvm.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/arch/x86_64/kvm.rs) | Ordinary KVM features; the probe checks each one. **Not verified** on WSL |
| Guest vsock, carried over Unix sockets | `backend.rs:715`, `vm.rs:231`, listeners at `backend.rs:514` | Only Unix sockets are needed on the host |
| Seccomp filters (Firecracker's default) | We never pass `--no-seccomp`: `backend.rs:497` | `SECCOMP_FILTER=y` |
| epoll, eventfd, timerfd | Firecracker | All `y` |
| Balloon with free page reporting | `backend.rs:721` | A guest kernel feature; ours has it. The host needs nothing special |
| Snapshot to a file and resume | `backend.rs:914`, `:1099` | Ordinary files. No userfaultfd |
| Resume with `clock_realtime` | `backend.rs:1104` | Needs a TSC-based host clock. KVM also accepts the Hyper-V clock ([`x86.c:2257`](https://github.com/microsoft/WSL2-Linux-Kernel/blob/linux-msft-wsl-6.18.68.2/arch/x86/kvm/x86.c#L2257)). The probe checks it |
| `cp --reflink=auto`, sparse files, hard links | `backend.rs:1367`, `disk.rs:54`, `backend.rs:2114` | ext4: no reflink, so a full copy. The root image holds about 24 MB of real data, so this is cheap |
| `/proc` boot id, pid start time | `record.rs:145`, `:205` | Yes. The boot id changes whenever the WSL VM restarts |
| `crane`, `mke2fs`, `resize2fs`, `e2fsck`, `cp` | `image.rs:352`, `:424`, `disk.rs:62`, `:71` | User-space tools; we ship them |
| Root, TAP, cgroups, jailer | Not used | Not needed |

**vsock.** Firecracker's page lists `CONFIG_VHOST_VSOCK=m` for the host, but the same page says its design bypasses vhost and uses Unix sockets ([vsock design](https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md)). Our code never opens a host vsock device. WSL has the module anyway.

**The KVM module.** WSL loads only `tun`, `ip_tables` and `br_netfilter` ([settings](https://learn.microsoft.com/en-us/windows/wsl/wsl-config)). Without systemd nothing loads `kvm_intel` or `kvm_amd`, so `/dev/kvm` is missing until someone runs `modprobe` ([WSL #13262](https://github.com/microsoft/WSL/issues/13262)). Our distribution must do it at boot as root. Load it with `nested=0`, which [Firecracker recommends](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md#nested-virtualization): version 1.18 otherwise shows VMX or SVM to our guests.

**Windows and CPU support**

- **Windows 11 only, x64 only.** WSL turns nested virtualization on by default there and off on Windows 10 and Arm ([`WslCoreConfig.h:329`](https://github.com/microsoft/WSL/blob/3.0.5/src/windows/common/WslCoreConfig.h#L329), [`WslCoreVm.cpp:1629`](https://github.com/microsoft/WSL/blob/3.0.5/src/windows/service/exe/WslCoreVm.cpp#L1629)).
- **Home edition works.** WSL 2 needs only the Virtual Machine Platform feature, present in every desktop edition ([FAQ](https://learn.microsoft.com/en-us/windows/wsl/faq)).
- **Intel and AMD.** Both have kernel modules. AMD has the worse record. The October update KB5127648 (builds ending `.9711`) silently removed nested virtualization, mostly on AMD ([WSL #41917](https://github.com/microsoft/WSL/issues/41917)). [KB5127936](https://support.microsoft.com/en-us/servicing/os/windows-11/2026/10/kb5127936-windows-11-25h2-26h2-update) (`.9818`) fixed it for 25H2 and 26H2. A December comment still reports it broken on a `.9711` build that has not received the fix.
- **VBS and Core Isolation.** One reporter in #41917 turned Core Isolation off and it changed nothing. I found no Microsoft statement about nested virtualization in WSL together with these. **Not verified**; the probe prints both.
- **Company policy.** `AllowWSL=0` blocks WSL. `AllowNestedVirtualization=0` forces nested virtualization off, not just the setting ([`WslCoreConfig.cpp:334`](https://github.com/microsoft/WSL/blob/3.0.5/src/windows/common/WslCoreConfig.cpp#L334)). Microsoft lists that among its [recommended Intune settings](https://learn.microsoft.com/en-us/windows/wsl/intune), so expect managed work PCs to fail.
- **Windows inside a VM** also needs the outer hypervisor to expose virtualization.

**Has anyone done this?** Yes. One write-up reports nearly a thousand Firecracker runs in two weeks on Windows 11, WSL 2.7.11, kernel 6.18 and an Intel i7-12700H, with a minimal VM ready in under 0.2 seconds ([mko.run](https://mko.run/firecracker-wsl2-rootless/)). It uses vsock and no network interface, like ours. It is one person's laptop. Firecracker itself says running inside a VM is "not well tested".

**What this means for the product:** a Windows update can take `/dev/kvm` away overnight. The app must check it at every start and say so plainly. It is not a one-time setup check.

## Question 2: Keeping the node available

| Event | What Windows and WSL do | What our control plane does today | What to do |
|---|---|---|---|
| WSL idle | Stops a distribution 15 s after its last Windows client exits, and the VM 60 s later ([defaults](https://learn.microsoft.com/en-us/windows/wsl/wsl-config)). Background daemons and systemd services do not count | Node goes offline | Keep one `wsl.exe` running `sf-node` in the foreground. A live client process cancels the timer ([`LxssUserSession.cpp:2926`](https://github.com/microsoft/WSL/blob/3.0.5/src/windows/service/exe/LxssUserSession.cpp#L2926)). No `.wslconfig` change |
| App window closed | Today the app exits (`apps/desktop/src-tauri/src/main.rs:55`) | Node goes offline if the app owned it | Keep running in the tray while the node is on |
| Sign-in | Nothing starts by itself. WSL runs per Windows user | Offline until sign-in | Per-user autostart entry. No admin. After a Windows Update restart, Windows may sign the user back in and lock the screen ([ARSO](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/component-updates/winlogon-automatic-restart-sign-on--arso-)) |
| Offline under 30 s | — | Nothing: the lease is 30 s (`crates/sf-cli/src/server.rs:398`) | Nothing |
| Offline 30 to 90 s | — | Prompts wait without using up their retries (`orchestrator.rs:1420`). The node reconnects and sessions attach again | Nothing |
| Offline over 90 s: sleep, lid, power cut | Everything pauses or dies | Every computer is marked failed, suspended ones included, and its sessions end (`crates/sf-db/src/computers.rs:699`). On return the node is told to **delete** them (`ingest.rs:929-939`) | **Issue 1**: keep persistent computers |
| WSL restarts, back within 90 s | New boot id. Processes gone, disks intact | Computers report `Crashed`, boot again, sessions resume. Limit: three restarts an hour. A suspended computer loses its memory image, keeps its disk | Good as it is |
| WSL update | The installer stops the WSL service, ending the VM ([`package.wix.in:291`](https://github.com/microsoft/WSL/blob/3.0.5/msipackage/package.wix.in#L291)). Since 3.0 updates come through Windows Update ([contributor comment](https://github.com/microsoft/WSL/issues/42599)) | As above, if quick enough | The app restarts the node with backoff |

**Sleep.** The app can ask Windows to stay awake with `PowerSetRequest`, without admin rights. Limits: closing the lid or choosing Sleep always wins, and on battery with Modern Standby the request ends five minutes after the sleep timeout ([Microsoft](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-powersetrequest)). So it works for a plugged-in PC.

**Resume is WSL's weakest area.** After standby or hibernation, WSL can stop accepting new sessions while old ones keep working ([#14005](https://github.com/microsoft/WSL/issues/14005), [#41777](https://github.com/microsoft/WSL/issues/41777)). A WSL contributor expected 3.0.5 to fix the second. Reports of full hangs continue ([#42599](https://github.com/microsoft/WSL/issues/42599), on an older version). Therefore:

- Require WSL 3.0.5 or later.
- Give every `wsl.exe` call a time limit.
- If WSL hangs, tell the user. Do not run `wsl --shutdown` without asking: it stops their other distributions too.

**Clock.** WSL runs `chronyd` against the host clock, but allows a sudden step only in the first three updates ([`main.cpp:3769`](https://github.com/microsoft/WSL/blob/3.0.5/src/linux/init/main.cpp#L3769)). The Hyper-V driver also steps the clock when the host signals a restore. Whether a sleep triggers that is **not verified**. Our guest has no clock correction except on resume from our own suspend. If a guest falls more than five minutes behind its node, HTTPS to hosts with bound secrets fails, because the proxy's certificates start five minutes in the past (`crates/sf-node/src/ca.rs:207`). Measure this in issue 5 before building a fix.

**Memory.** WSL gets half the PC's RAM and the node offers 75% of that (`crates/sf-node/src/main.rs:324`). A 16 GB PC offers about 6 GB: three default computers at most. A 32 GB PC offers about 12 GB. These limits are shared with the user's own distributions, so pass an explicit `--memory-mib` and never edit `.wslconfig`, which is global.

**Disk.** The distribution's virtual disk grows to 1 TB by default and does not shrink by itself. Cap it when installing with `--vhd-size` and offer `wsl --manage <name> --compact` later. The node counts the disk it has promised and never checks real free space, so a full Windows drive fails computers mid-write. The app should refuse setup with less than 60 GB free.

## Question 3: Provisioning

**Decision: our own distribution.** Installing into the user's distribution means their packages, their users, their `wsl.conf` and their mounts. It also puts our node next to their SSH keys.

**Format.** A `.wsl` file is a tar archive with an extra config file; it needs WSL 2.4.4 or later ([guide](https://learn.microsoft.com/en-us/windows/wsl/build-custom-distro)). `wsl --import` accepts the same archive but cannot limit the disk size. **Use `wsl --install --from-file`** with `--name`, `--location`, `--vhd-size` and `--no-launch`. Its code path registers the archive directly, with no elevation step ([`WslClient.cpp`](https://github.com/microsoft/WSL/blob/3.0.5/src/windows/common/WslClient.cpp#L535)). Set `shortcut.enabled=false` and `windowsterminal.enabled=false` in `/etc/wsl-distribution.conf`, or it adds Start menu and Terminal entries.

**How each part gets there**

| Part | How |
|---|---|
| Kernel and modules | Microsoft's. We ship none |
| `sf-node` | Our build is linked to `/nix/store/…-glibc-2.44` and will not start on Ubuntu. Copy its Nix closure into the archive, as `scripts/build-guest-image` already does with `copy_closure`. No Nix inside WSL |
| `firecracker`, `crane`, `e2fsprogs` | The same closure, from the pinned nixpkgs |
| `modprobe`, `sh`, `cp` | kmod and busybox, same way. `cp` must be GNU cp: busybox may not accept `--reflink` (**not verified**) |
| Guest kernel, root image, agent image | Unchanged files from `scripts/build-guest-image` |

**Size, measured here with gzip**

| Part | Download | On disk |
|---|---|---|
| Node, Firecracker, tools and their libraries | 45 MB | 120 MB |
| Guest kernel and root image | 15 MB | 66 MB |
| Agent image before Rust and Postgres were added (#385) | 496 MB | 1.3 GB |
| What Rust and Postgres add | 523 MB | 1.6 GB |
| **Total** | **about 1.1 GB** | **about 3 GB** |

The last two rows are an old image plus a separate measurement, not one real build. Issue 4 must measure the real one. A smaller image without Rust and Postgres is a possible later saving, not a first-version choice: a session must behave the same on both kinds of node.

**Verification.** The app carries the SHA-256 of the exact payload it was built with, downloads it from the GitHub release over HTTPS, checks it, then installs. This is as trustworthy as the installer, which is unsigned today.

**Updates.** Never reinstall the distribution: that would delete the computers and the node's identity. Send the new files into the running distribution, unpack them beside the old version, switch a symlink, restart `sf-node`. Running computers survive a node restart. Suspended ones do not survive a change of Firecracker or agent image (`record.rs:369`). Only the changed part needs downloading, so keep the runtime and the agent image as two files.

**Rights and restarts**

| Step | Administrator | Restart |
|---|---|---|
| Install WSL when missing | Yes | [Yes](https://learn.microsoft.com/en-us/windows/wsl/install) |
| Turn on virtualization in firmware | Outside Windows | Yes |
| Install, run, update or remove our distribution | No, from the source (**not verified** by a run) | No |
| Autostart, keep-awake request | No | No |

## Question 4: Join and ownership

**Almost nothing is left to build.** Decision 40 is implemented on top of pools and join tokens, which is the smaller version the question asks for:

- `POST /v1/me/personal-node/join-token` gives a 15-minute token for the caller's own pool.
- `GET`, `PUT` and `DELETE /v1/me/personal-node` show it, set the preference and remove it.
- The scheduler gives the owner's computers to that node first and never places anyone else's there (`placement.rs:109`).

No screen in `web/` uses these routes yet.

**Three gaps:**

1. **Offline means deleted** (question 2). Fix with issue 1.
2. **Others can still get in after placement.** Any member with `computers.attach` in the project can start a session on an existing computer there by its id (`crates/sf-server/src/http/sessions.rs:759`). The same permission opens a shell and the files (`exec.rs:117`, `files.rs:535`), and `computers.manage` stops or deletes it. Neither checks who owns the node. The default Member role has both (`crates/sf-core/src/authz.rs:176`). On shared nodes this is by design. On a personal node it breaks "never used for anyone else". Fix with issue 2.
3. **The address in the token reply can be wrong.** It uses `ws://` unless a proxy sets `x-forwarded-proto` (`crates/sf-server/src/http/nodes.rs:86`), and `sf-node` accepts plain `ws` to anywhere. The app must build the address from the saved instance URL, which already refuses plain HTTP to public hosts.

**Private goals on the PC.** Keep today's behaviour, including scheduled runs, once issue 1 is in. The owner's work is what the node is for.

## Question 5: Security

**The boundary is the microVM.** WSL is not one, and should not be described as one.

| Who | Windows files | Windows programs | Home network |
|---|---|---|---|
| **The agent, inside the guest** | No. No shared folder exists | No | Private addresses refused by the proxy. **Public IPv6 addresses of home devices are allowed** |
| **The node, or an attacker who escaped into it** | By default yes, as the Windows user, through `/mnt/c` | By default yes | Yes, through WSL's network |

**The IPv6 gap.** The proxy refuses addresses that are not public (`crates/sf-node/src/egress.rs:189`). Home devices often have public IPv6 addresses, and those pass. WSL's default NAT mode has no IPv6; [mirrored mode](https://learn.microsoft.com/en-us/windows/wsl/networking) adds it, and many developers use mirrored mode. A default-allow session could then reach a home printer or NAS. The router's own public IPv4 address may also answer from inside. Issue 3 closes the first. The second cannot be detected reliably from inside WSL; state it as a known limit.

**Settings that reduce what an escape reaches**, in our distribution's `/etc/wsl.conf`:

```ini
[automount]
enabled=false
mountFsTab=false

[interop]
enabled=false
appendWindowsPath=false

[user]
default=sf

[boot]
command=/sbin/sf-boot
```

`/sbin/sf-boot` runs as root. It loads the KVM module and gives `/dev/kvm` to the `sf` group. Then everything runs as `sf`.

**These settings are not enough alone.** Microsoft says drives can still be mounted by hand with automount off, and root can do that. So the archive must contain no `sudo` and no setuid programs, and `sf-node` and Firecracker must never run as root. They do not need to.

**What stays shared.** All of a user's distributions share one kernel, one network and `/mnt/wsl`. Two consequences: the node's user id must not be 1000, which is the user's own id in Ubuntu, and nothing of ours may be written to `/mnt/wsl`. A kernel exploit from inside our distribution reaches the user's other distributions.

**A better boundary may come.** WSL containers run in a separate VM, but have no nested virtualization yet ([#40736](https://github.com/microsoft/WSL/issues/40736)). Revisit when they do.

**What we must enforce, not only configure:**

- The start script in our distribution refuses to run `sf-node` as root, or when `/mnt/c` is mounted or interop is on. `sf-node` itself needs no change.
- MicroVM isolation stays the minimum; the default `--min-isolation` already gives that.
- Before joining, the app names the instance and says that its administrators can run code on this PC, inside microVMs, using its internet connection.

## Question 6: The probe

`scripts/probe-wsl-node.ps1`. To run it on Windows 11:

1. Copy the file to the PC, for example to Downloads.
2. Open PowerShell normally, not as administrator, and go to that folder: `cd $HOME\Downloads`
3. Run: `powershell -NoProfile -ExecutionPolicy Bypass -File .\probe-wsl-node.ps1`
4. Send back the whole output. It ends with READY or NOT READY and the reasons.

It needs WSL and one WSL 2 distribution. If either is missing it says how to install it; installing WSL needs an administrator and a restart.

It installs nothing and writes no file. It does two temporary things: it starts WSL if it is stopped, and it loads the KVM module if it is not loaded. Both end when WSL next stops. It prints no user name, host name, distribution name or path.

**How it was checked, without Windows:**

- The Linux half passes `bash -n` and ran here under `dash`. It only read this machine: KVM was already loaded, and it reported all 14 capabilities present.
- The whole script parses in PowerShell 7.6.9 and ran against a fake `wsl.exe` and fake Windows data. Cases: working PC, affected AMD build, WSL missing, nested virtualization blocked by policy, WSL hanging. The fake user and host names did not appear in any output.
- **Not verified:** Windows PowerShell 5.1, and every real Windows or WSL answer.

READY means the parts exist. It does not mean a microVM boots. That is gate 2.

## Question 7: Issues

Order: the probe first. Then 1 to 4 in parallel. Then 5, which decides whether 6 to 8 happen.

### 1. Keep persistent computers when a personal node goes offline

- **Scope.** When the grace period ends for a node in a personal pool, end the sessions as today, but fail only ephemeral computers. Persistent ones keep their state. On return the existing reconciliation adopts them or boots them again. Removing the personal node still destroys everything. Shared nodes do not change.
- **Files.** `crates/sf-db/src/computers.rs`, `crates/sf-server/src/control/ingest.rs`, `docs/architecture.md` (including the outdated host reboot row).
- **Accept when.** After the grace period a persistent computer on a personal node is not failed and receives no destroy command when the node returns; one reported as crashed is started; an ephemeral one is failed; a shared node behaves as before; starting work while the node is offline gives a clear "node offline" error.
- **CI.** All of it, with Postgres and the fake backend.

### 2. Only the owner may use computers on a personal node

- **Scope.** Attaching a session, exec, files, start and stop on a computer whose node is personal require the owner. Others get "not found". Organisation owners and admins may still delete it.
- **Files.** `crates/sf-server/src/http/{sessions,computers,exec,files}.rs`, `crates/sf-db/src/computers.rs`.
- **Accept when.** A second member with the default role is refused on every route above, the owner is not, and shared nodes behave as before.
- **CI.** All of it.

### 3. The egress proxy refuses the node's own networks

- **Scope.** Refuse destinations inside any network directly attached to the node, IPv4 or IPv6, read from the interface and route tables and refreshed when they change. Applies to every node.
- **Files.** `crates/sf-node/src/egress.rs`, one new module in `crates/sf-node/src`.
- **Accept when.** With a fixture holding `2001:470:1:2::/64` as an attached network, an address in it is refused and one outside it is allowed; the connection to the instance itself still works when the instance is on that network.
- **CI.** All of it, with route tables as text fixtures.

### 4. Build the WSL payload

- **Scope.** `scripts/build-wsl-node` produces two files with SHA-256 sums: the distribution archive (runtime closure, `wsl.conf`, boot and start scripts, user `sf` with an unusual id) and the guest images. The start script reads the join token from standard input, never from the command line.
- **Files.** `scripts/build-wsl-node`, `nix/wsl-node/`, `scripts/README.md`, a job in `.github/workflows`.
- **Accept when.** In a chroot of the archive on Ubuntu, `sf-node --help`, `firecracker --version`, `resize2fs -V` and `cp --reflink=auto` work; there are no setuid files; the start script refuses root and refuses a visible `/mnt/c`; the real sizes are printed.
- **CI.** All of that. Not the installation into WSL, not `/dev/kvm`.

### 5. Trial on the owner's PC, by hand (gate)

- **Scope.** Install the archive, join with a token from the existing route, and use it. No desktop code.
- **Files.** The results, added to this report.
- **Accept when.** One session completes a prompt; a private goal's computer suspends and resumes; the node survives `wsl --shutdown`, a restart of Windows and ten minutes of sleep; the guest clock is within a minute of real time afterwards; boot time, memory and disk are recorded; `/mnt/c` and Windows programs are unreachable from the distribution.
- **CI.** None. This needs the PC.
- **Stop when.** Firecracker does not boot, or WSL needs a Windows restart after ordinary sleep more than once in a week.

### 6. WSL control in the desktop core

- **Scope.** In `sf-desktop-core`, behind a small command-runner trait: detect Windows, WSL and version, install state and policy; download and verify; install, start, stop, update and remove; restart with backoff; time limits on every call. No user interface.
- **Files.** `crates/sf-desktop-core/src/wsl/`, `crates/sf-desktop-core/src/lib.rs`.
- **Accept when.** Tests cover each state change, a wrong hash, a hang, an interrupted installation, an update that keeps the state directory, and translated `wsl.exe` output.
- **CI.** All logic on Linux with a fake runner; compile and unit tests on the existing Windows job.

### 7. "Use this PC" in the app

- **Scope.** Loopback routes under `/desktop/node` and one card in the web UI, shown only in the app: check, consent text naming the instance, progress, on or off, memory limit, status, remove. Memory defaults to 75% of what WSL has.
- **Files.** `crates/sf-desktop-core/src/proxy.rs`, `web/src/pages/NodesPage.tsx`, one new component, `web/src/api.ts`.
- **Accept when.** Setup cannot start without consent; each failure from issue 6 has a plain message with a next step; removing deletes both the server record and the distribution; a browser never shows the card.
- **CI.** All of it except the real result.

### 8. Stay running

- **Scope.** Tray icon while the node is on, start at sign-in, keep awake while plugged in when the user turned that on, and a check of `/dev/kvm` at each start.
- **Files.** `apps/desktop/src-tauri/` (`Cargo.toml` gains `tauri-plugin-autostart` and Tauri's `tray-icon` feature), `crates/sf-desktop-core/src/wsl/`.
- **Accept when.** Closing the window leaves the node online; Quit stops it after a warning if computers are running; after sign-in the node is online without opening the window; losing `/dev/kvm` shows a message naming Windows Update as the likely cause.
- **CI.** Compile and state logic. The rest is a written checklist on the PC.

Left out: Windows 10, Arm, Docker Desktop, folder sharing, moving computers between nodes, running before sign-in, and a watchdog that restarts WSL for everyone.

## Decisions

**For the owner:**

1. **May the app keep the PC awake while plugged in?** It costs electricity and makes the node useful overnight. Recommendation: offer it, off until chosen.
2. **Should personal nodes stay on by default for an instance?** They shipped on; report 11 recommended off. Recommendation: on for self-hosted, off for the hosted service.
3. **Buy a code-signing certificate before giving this to other people?** An unsigned app that installs a Linux system and runs at sign-in will trigger Windows warnings. Recommendation: not needed for the owner's own PC, required before anyone else's.
4. **Is a download of about 1.1 GB and 60 GB of free disk acceptable?** Recommendation: yes for the first version.

**Decided here:** our own distribution, installed with `wsl --install --from-file`; Microsoft's kernel; no change to `.wslconfig`; WSL 3.0.5 or later; Windows 11 x64 only; no root; persistent computers are kept when the PC is off; private goals run on the PC; new work falls back to shared nodes (decision 40, unchanged).

## Not verified

- That Firecracker with our kernel and images boots under WSL on any PC of ours.
- Snapshot and resume under WSL, and the guest clock after Windows sleeps.
- That computers survive a restart of the app without WSL stopping them, and that the distribution installs without administrator rights.
- That WSL accepts an archive this small. Its own start-up may need programs we did not list.
- Performance and battery use. Nested KVM is slower for work that leaves the guest often; no numbers of ours exist.
- Nested virtualization with Memory Integrity on, as a statement from Microsoft.
