# 01 — Self-hosted sandbox runtimes for Linux swarms

*Research date: 2026-12-15. Repo metadata (stars, last push, latest release) was pulled live from the GitHub API and crates.io on that date. Claims not checked against a primary source are marked **(unverified)**. Vendor benchmark numbers are the vendors' own unless stated otherwise.*

Scope: the **self-hosted Linux swarm** backend. Customers (or we) bring N Linux hosts, install our Rust node agent on each, and our control plane schedules agent "computers" onto them. We need ephemeral computers (sub-second to few-second start, thrown away) and persistent computers (disk survives stop/start, ideally snapshot/fork/pause). Workloads are untrusted LLM-driven code: shell, `docker build`, browsers.

---

## 1. TL;DR

**Recommendation: build our node agent directly on Firecracker (the `firecracker` + `jailer` binaries, driven over their REST-over-UDS API from our own Rust code), with a small Rust guest agent over vsock. Use gVisor (`runsc`) as the second engine on hosts without `/dev/kvm`. Do not build the platform on BoxLite, but keep it (or microsandbox) as a candidate for a "local/dev" backend behind the same trait.**

Why Firecracker:

1. **It has the strongest isolation for the least code.** It is a KVM microVM with about 5 emulated devices and a jailer (seccomp, cgroups, chroot), and it has run AWS Lambda and Fargate for years. The spec promises ≤125 ms to `/sbin/init`, ≤5 MiB VMM overhead, and about 12 ms to API-ready ([SPECIFICATION.md](https://github.com/firecracker-microvm/firecracker/blob/main/SPECIFICATION.md)).
2. **Snapshot, pause/resume and fork are mature.** It supports full and diff snapshots, userfaultfd lazy restore, balloon, and virtio-mem hotplug. This is exactly what E2B runs in production for create-from-template, auto-pause and resume ([e2b-dev/runtime](https://github.com/e2b-dev/runtime)). Ephemeral "boot" becomes "restore a pre-booted template", which takes tens of ms.
3. **It runs on both architectures.** x86_64 and aarch64 (Graviton up to Graviton5) are production-supported ([FAQ](https://github.com/firecracker-microvm/firecracker/blob/main/FAQ.md), [v1.17.0](https://github.com/firecracker-microvm/firecracker/releases)).
4. **The same VMM covers AWS.** On `.metal`, on the C8i/M8i/R8i nested-virt instances AWS opened in Feb 2026 ([The Register](https://www.theregister.com/2026/02/17/nested_virtualization_aws_ec2/)), and **without KVM on ordinary EC2 instances via the new Nitro Sandboxes backend in v1.18.0 (Nov 2026)** ([docs](https://github.com/firecracker-microvm/firecracker/tree/main/docs/nitro-sandboxes)). Nitro Sandboxes have no snapshot or pause, though.
5. **It is healthy.** Apache-2.0, 38.5k★, releases every 1–2 months (v1.18.0, 2026-11-09), and an AWS-funded team with several committers at 550–950 commits each.

What we must build ourselves (estimates, **unverified**): about 6–10 engineer-weeks for an ephemeral MVP, and about 6–8 more for persistent boxes, fork and egress policy. That work is:
- converting OCI images to ext4 rootfs
- the guest kernel build (with Docker-capable config)
- TAP + netns + nftables networking with an egress proxy
- reflink/thin-provisioned disks
- the snapshot store
- the guest agent (exec/PTY/files/ports over vsock)

E2B's Apache-2.0 runtime is the reference design to copy ideas from.

**Fallback for hosts without KVM (in order):**
1. **Enable nested virtualization.** GCP and Azure have it; AWS added it on C8i/M8i/R8i in Feb 2026; Proxmox and ESXi have a toggle. Then use Firecracker as normal.
2. **gVisor (`runsc`, systrap platform).** It needs no KVM and works on x86_64 and arm64. It is OCI-native, supports Docker-in-gVisor, and checkpoint/restore got about 5× faster in 2026: a 2 GiB sandbox restores in 71 ms from page cache or 939 ms from disk ([gVisor blog, 2026-11-12](https://gvisor.dev/blog/2026/11/12/checkpoint-restore/)). Isolation is weaker than a VM but far stronger than runc. Sandstorm (Rust, 2026) made exactly this choice: gVisor by default, Firecracker per node where KVM exists ([deeplethe/sandstorm](https://github.com/deeplethe/sandstorm)).
3. **PVM-patched host kernel.** It runs Firecracker on any x86_64 VM without nested virt, but it is out-of-tree and x86-only, so offer it only to customers who accept a custom kernel ([Alex Ellis](https://blog.alexellis.io/how-to-run-firecracker-without-kvm-on-regular-cloud-vms/)).
4. **Never:** plain Docker/runc or Sysbox for multi-tenant untrusted code.

**On BoxLite specifically:** it is the best "time-to-demo" option, and its feature list is close to ours. But it is pre-1.0 (v0.16.4, 2026-12-11) and ships breaking changes almost weekly. It is **mid-rewrite**: it is replacing libkrun with its own VMM, which is experimental and Linux x86_64-only today ([design doc](https://github.com/boxlite-ai/boxlite/blob/main/docs/contributing/architecture/vmm/README.md)). Memory checkpoints landed only in Nov–Dec 2026. Networking goes through gvproxy, a Go userspace stack. It had two CVEs in May 2026, about 45% of commits come from one author, and the company is now pushing BoxLite Cloud. These are the wrong properties for the foundation of a multi-tenant swarm, though fine for a laptop backend.

---

## 2. Comparison table

Legend for isolation: **VM** = hardware virtualization with a separate guest kernel. **UK** = user-space kernel. **CT** = shared host kernel. Boot = cold boot to usable unless noted. "Fork" = clone a *running* machine including memory.

| Option | Isolation | Needs KVM | Arch | Cold boot / restore | Mem snapshot · pause · fork | Persistent disk | Docker inside | Rust integration | License · health (2026-12-15) | Verdict |
|---|---|---|---|---|---|---|---|---|---|---|
| **Firecracker (direct)** | VM, minimal device model + jailer | Yes (or Nitro Sandboxes on EC2, PVM) | x86_64, aarch64 | ≤125 ms boot; snapshot restore in tens of ms | ✅ full+diff, uffd lazy · ✅ · ✅ (restore one snapshot N times) | raw file / block dev, vhost-user-blk, pmem; no qcow2, no virtio-fs | ✅ with suitable guest kernel | Daemon-per-VM + REST over UDS; thin client easy; `fctools` is small | Apache-2.0 · 38.5k★ · v1.18.0 (Nov 9) · very active | **Primary** |
| Firecracker via firecracker-containerd | VM | Yes | x86_64, aarch64 | — | — | — | — | Go | **Archived 2026-11-10** | Dead |
| **Cloud Hypervisor** | VM, larger device model | Yes | x86_64, aarch64 | ~100–300 ms **(unverified)** | ✅ snapshot/restore, uffd demand paging (v52+) · ✅ · possible, less proven | qcow2 (v3 features), raw, virtio-fs, vhost-user, hotplug, live migration | ✅; also **nested KVM in guest** | REST/D-Bus API; `cloud-hypervisor-client` crate (unofficial) | Apache-2.0/BSD-3 · 6.7k★ · v55.0 (Nov 19) · very active | **Second VMM** for GPU / nested-virt / Windows classes later |
| **BoxLite** | VM (libkrun; own VMM experimental) + jailer | Yes (HVF on macOS) | x86_64, arm64, macOS arm64 | "sub-second"; no published numbers | 🟡 disk snapshot/clone stable; RAM checkpoint + pause/resume new (v0.15–0.16, Nov–Dec 2026) | per-box qcow2 CoW, clone, export | ✅ since v0.12 | **In-process Rust crate** (`boxlite`), plus CLI and `boxlite serve` | Apache-2.0 · 2.8k★ · v0.16.4 (Dec 11) · very active, bus factor ≈1–2 | Prototype / local-dev backend only |
| **microsandbox** | VM (msb_krun = libkrun fork) | Yes (HVF, WHP) | x86_64, arm64, macOS arm64 | "<100 ms" on M1 (vendor) | ✅ full snapshot incl. RAM, fork with CoW memory | disk snapshots, CoW | **(unverified)** | In-process Rust crate (`microsandbox`) | Apache-2.0 · 9.5k★ · v0.8.5 (Dec 11) · beta | Better than BoxLite on fork today; same libkrun caveats |
| **smolvm** (2026) | VM (libkrun) | Yes (HVF, WHP) | x86_64, aarch64, macOS arm64 | "<200 ms to agent ready" (vendor) | ✅ checkpoint (RAM+CPU+disk), branch (CoW), pause | persists across restarts; portable `.smolmachine` | **(unverified)** | In-process Rust crate (`smolmachines`) | Apache-2.0 · 7.4k★ · very active, ~1 main author | Watch; local-dev candidate |
| libkrun / krunvm | VM, "partially isolated" library VMM | Yes | x86_64, aarch64, macOS | <200 ms (claims) | ❌ upstream (forks add it) | virtio-blk, virtio-fs | ✅ | C/Rust library; `krun-sys` | Apache-2.0 · libkrun v1.19.8; **2.0 on main, breaking** · Red Hat-led | Building block only |
| **gVisor (runsc)** | UK (Sentry intercepts syscalls; ~53–68 host syscalls) | **No** (systrap); optional KVM platform | x86_64, arm64 | ~150 ms; restore 71 ms–1 s (2 GiB) | ✅ checkpoint/restore, cross-host · pause · ✅ restore N copies | OCI rootfs + overlay; host volumes via gofer | ✅ Docker-in-gVisor (supported, some limits) | OCI runtime CLI or containerd shim; Go | Apache-2.0 · 20k★ · weekly releases · Google; reportedly donated to CNCF Oct 2026 | **No-KVM fallback** |
| Kata Containers 4.x | VM per pod (QEMU / CH / Dragonball / OpenVMM) | Yes | x86_64, aarch64 (+s390x, ppc64le) | +150–300 ms over runc | ❌ no user-facing checkpoint | via containerd snapshotters / virtio-fs | ✅ (Docker "only tested with QEMU") | containerd shim; runtime-rs is Rust but not an embeddable SDK | Apache-2.0 · 9.3k★ · 4.4.0 (Nov 17) | Only for a K8s backend |
| Sysbox | CT + user-ns + syscall interception | No | x86_64, arm64 | ~runc | ❌ | container layers | ✅ (its purpose) | runc-compatible runtime | Apache-2.0 · v0.7.2 (Nov 23) · Docker-sponsored, slow; 2 CVEs Dec 2026 | Not for untrusted multi-tenant |
| Hardened Docker/Podman/containerd (userns, seccomp, AppArmor, rootless) | CT | No | all | <1 s | CRIU (fragile) | overlay/volumes | DinD needs privileges or Sysbox | `bollard`, `containerd-client` | Apache-2.0 · healthy | Trusted/first-party code only |
| crosvm | VM (ChromeOS) | Yes | x86_64, aarch64 | fast **(unverified)** | experimental | virtio-fs, qcow2 | ✅ | CLI + control socket; no releases | BSD-3 · 1.4k★ · Google ChromeOS-driven | No product focus; skip |
| QEMU (`microvm` machine) | VM, large C codebase | Prefer KVM; **TCG works without KVM but ~5–20× slower** | everything | ~100–300 ms with microvm + direct boot **(unverified)** | ✅ savevm/migration | qcow2, everything | ✅ | QMP JSON; no Rust SDK | GPL-2.0 · healthy | Last resort; large attack surface |
| Incus 7.x (Incus clusters) | CT (system/OCI) or VM (QEMU) | VMs only | x86_64, aarch64 | CT < 1 s; VM seconds **(unverified)** | ✅ VM stateful snapshots, live migration | ZFS/btrfs/LVM/Ceph, snapshots, qcow2 | ✅ | REST API; `incus-client` (tiny, auto-generated) | Apache-2.0 · v7.7.0 (Nov 27) · 7.0 LTS to 2031 | Viable for **persistent-only** boxes; not sub-second |
| KubeVirt | VM (QEMU/libvirt in a pod) | Yes | x86_64, aarch64 | tens of s **(unverified)** | ✅ snapshots, live migration | PVC/CDI | ✅ | `kube` crate + CRDs | Apache-2.0 · v1.10.0 (Nov 18) | Too heavy unless the customer is K8s-only |
| K8s agent-sandbox (SIG Apps) | delegates (gVisor/Kata RuntimeClass) | depends | depends | pod scheduling seconds | pause/resume; no snapshot | PVC | via runtime | `kube` crate + CRDs | Apache-2.0 · v1.0.14 (Dec 10) · Google-heavy | Future **K8s backend**, not swarm |
| **E2B runtime** (ex-`e2b-dev/infra`) | VM (Firecracker) | Yes | x86_64 (arm **unverified**) | create from snapshot; uffd | ✅ pause/resume/snapshot, auto-pause | template diffs in object storage | ✅ | Go platform + REST API; `envd` guest agent | Apache-2.0 · 2.0k★ · very active | **Reference architecture**; adopt only if we accept a Go stack + PG/Redis/ClickHouse/S3 |
| OpenSandbox (AAIF, Alibaba origin) | Docker / K8s / Kata / "Fast Sandbox" = Firecracker + OverlayBD | backend-dependent | — | 65 ms P50 create (Fast Sandbox, vendor) | ✅ on Fast Sandbox | — | — | Python server; Go/Py/TS/Java/C# SDKs | Apache-2.0 · 18.5k★ · release-1.3.1 (Dec 14) | Watch; control plane overlaps ours |
| Sandstorm (2026) | gVisor (default) or Firecracker | No (gVisor) | **(unverified)** | resume 0.1–0.2 s; clone ×20 in 361 ms (vendor) | ✅ freeze / snapshot / clone tiers | volume + snapshots | **(unverified)** | **Rust**, single `sandstormd` | Apache-2.0 · 5.7k★ · created May 2026 | Closest architecture to ours; read the code |
| OpenKruise Agents | K8s operator, E2B-compatible API | depends | — | — | hibernate / checkpoint (incl. GPU memory) | — | — | CRDs + E2B SDK | Apache-2.0 · 334★ · CNCF sub-project | K8s-only |
| Daytona OSS | Docker-based sandboxes | No | — | — | — | — | — | — | **Archived 2026-10-03; went closed source June 2026**. AGPL fork "Nightona" has 31★ | Avoid |
| Arrakis | VM (Cloud Hypervisor), snapshot/backtrack | Yes | x86_64 | — | ✅ | — | — | Go | AGPL-3.0 · **no push since 2025-06** | Stale |
| OpenHands runtime | Docker container (agent-server image) | No | — | — | ❌ | volumes | via docker.sock (dangerous) | Python | MIT | Not an isolation layer |
| Docker Sandboxes (`sbx`) | VM per sandbox with private Docker Engine | Yes | x86_64, arm64 | — | — | — | ✅ | CLI | Proprietary-ish, single-user dev tool | Not a fleet runtime |
| Hyperlight / Unikraft | micro-VM without a general OS / unikernel | Yes | — | ms | — | — | ❌ | Rust (Hyperlight) | Apache/BSD | Wrong shape (no shell, no Docker) |

---

## 3. Per-option notes

### 3.1 BoxLite — `boxlite-ai/boxlite`
- **What it is:** an embeddable micro-VM runtime written in Rust. Each "Box" is an OCI image running under its own guest kernel. You can use it as an in-process library (Tokio, async-first crate `boxlite`), as a CLI, or as `boxlite serve` (REST + web console). SDKs exist for Python, Node, Go, Rust and C. ([README](https://github.com/boxlite-ai/boxlite), [docs index](https://docs.boxlite.ai/llms.txt))
- **Isolation:** KVM (Linux) or Hypervisor.framework (macOS), plus a Firecracker-style **jailer** around the shim process: namespaces, pivot_root, seccomp-BPF, privilege drop, cgroups v2. On macOS it uses Seatbelt. ([security docs](https://docs.boxlite.ai/architecture/security-and-isolation), [core components](https://docs.boxlite.ai/architecture/core-components))
  - Sharp edge: the Rust API defaults to the full jailer, but `SecurityOptions()` in Python with no fields turns every layer off.
- **VMM:** the default engine is still **libkrun** (vendored fork `boxlite-ai/libkrun`). The repo states "BoxLite is replacing libkrun and libkrunfw with a virtualization stack it owns", and the new VMM becomes the default at milestone M5. The native engine is "Linux x86_64 only, behind the `native` feature… experimental opt-in" (`src/boxlite/src/vmm/native/mod.rs`; [VMM design](https://github.com/boxlite-ai/boxlite/blob/main/docs/contributing/architecture/vmm/README.md)). Expect large churn through 2027.
- **Networking:** user-mode stack via **gvproxy** (Go, linked over FFI, `src/boxlite/src/net/gvproxy/`). It has an egress allow-list (`allow_net`), port forwarding, and secret injection at the host proxy. Throughput of a userspace TCP stack for multi-GB `docker pull` and `npm install` is **unverified**.
- **Storage:** digest-keyed image cache, per-box qcow2 CoW, clone, `.boxlite` export/import. Clones depend on their source, so you cannot delete a parent that still has clones. Disk snapshots are disk-only. Memory checkpoints (`RamSnapshotVm`, [issue #2111](https://github.com/boxlite-ai/boxlite/issues/2111)) arrived over these releases:
  - v0.15.0 (Nov 24): x86 KVM VM snapshot
  - v0.16.0 (Dec 1): `VmControl` pause/resume
  - v0.16.4 (Dec 11): full-VM state
  - The first phase is Rust/CLI-only and excludes REST/`serve`. ([releases](https://github.com/boxlite-ai/boxlite/releases))
- **Other features:** Docker-in-box (v0.12), virtio-mem RAM resize and online disk growth (v0.15), BrowserBox/ComputerBox presets. Boot latency docs give no numbers. A March 2026 third-party claim of "sub-50 ms" is **unverified**.
- **Health:** Apache-2.0, created 2025-12-07, 2.8k★, 604 open issues, about 100 commits in the last 10 days. The top contributor has 708 commits; the next has 114. There were two CVEs in v0.9.0 (May 2026). Companion **BoxLite Cloud** is a commercial hosted product. `boxlite serve` lacks network/tunnel and images endpoints, and volume routes return 400 ([reference](https://github.com/boxlite-ai/boxlite/blob/main/docs/reference/README.md)).
- **Users claimed in the README:** Pydantic AI, Databricks Omnigent, Alibaba AgentScope Runtime (as integrations, **unverified** as production).
- **Verdict:** the feature checklist fits us well, but the foundation is moving and the bus factor is low. Use it to prototype the guest UX or for a macOS dev backend. Do not put a multi-tenant swarm on it in 2026.

### 3.2 Firecracker — `firecracker-microvm/firecracker`
- **Isolation:** KVM with a minimal device model: virtio-net, virtio-blk, vsock, balloon, serial, plus newer virtio-mem, pmem and PCI. It ships a `jailer` (chroot, namespaces, seccomp, cgroups, uid drop) ([jailer.md](https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md)). It is the smallest-surface production VMM.
- **Performance:** ≤125 ms boot, ≤5 MiB overhead, 6–60 ms to API socket, up to 25 Gbps network and 1 GiB/s block ([SPECIFICATION.md](https://github.com/firecracker-microvm/firecracker/blob/main/SPECIFICATION.md)).
- **Snapshots:** full and diff snapshots, userfaultfd-based lazy memory loading, `huge_pages` on restore (v1.17), VMClock/VMGenID for clock and entropy safety after restore (v1.15). Pause/resume API.
  - Sharp edges:
    - The snapshot format changes between releases (v1.16.2 broke compatibility with 1.16.0/1.16.1). **Pin the FC version per node pool and record it in snapshot metadata.**
    - Snapshots are CPU-model-sensitive, so use CPU templates for cross-host restore.
    - Restoring one snapshot N times requires network identity tricks: a netns per clone with an identical guest IP, then NAT.
- **2026 additions:** PCI device hotplug (developer preview), VFIO **device passthrough (developer preview, so GPUs become possible)** ([device-passthrough.md](https://github.com/firecracker-microvm/firecracker/blob/main/docs/device-passthrough.md)), virtio-mem memory hotplug, Graviton5, bzImage on x86.
- **Nitro Sandboxes (v1.18.0, 2026-11-09):** Firecracker drives `/dev/nitro_enclaves` instead of `/dev/kvm`, so it runs on non-metal EC2 with no nested virt. It has the same API, jailer and TAP networking. Limits:
  - **no snapshots, no pause, no balloon/virtio-mem, no overcommit of memory**
  - UEFI/EIF boot, PCIe only
  ([comparison-with-kvm.md](https://github.com/firecracker-microvm/firecracker/blob/main/docs/nitro-sandboxes/comparison-with-kvm.md)). This is excellent for the **AWS backend's ephemeral tier** and irrelevant for customer swarms.
- **Gaps:**
  - no virtio-fs: use a guest agent for file sync, or a block device
  - no qcow2: use raw files with reflink, LVM-thin or ZFS zvols, or vhost-user-blk
  - no live migration: snapshot, move, restore (seconds of downtime)
  - no macOS host
  - no nested KVM inside the guest, so no Android emulators or VMs-in-VM
- **Rust SDKs:**
  - [`fctools`](https://github.com/rust-firecracker/fctools) (MIT, 0.6.0 on crates.io is x86_64-only; the README lists 0.7.x with aarch64, **unverified** on crates.io; 19★, effectively one maintainer)
  - `firecracker-rs-sdk` (0.1.0, 2025, stale)
  - `firepilot` (2023)
  - **Recommendation:** hand-write a ~1–2 kLOC client over the published OpenAPI spec (hyper + Unix socket), and spawn `jailer` ourselves. The API surface is small and stable.
- **Ecosystem changes:** `firecracker-containerd`, `firectl` and `firecracker-go-sdk` were **all archived on 2026-11-10**, with AWS pointing at Nitro Sandboxes. That signals AWS will not maintain an orchestration layer. We own it.
- **Users:** AWS Lambda and Fargate, E2B ([runtime README](https://github.com/e2b-dev/runtime)), OpenSandbox "Fast Sandbox", Sandstorm, PandaStack, CodeSandbox and Fly.io (historically; **unverified** current status).

### 3.3 Cloud Hypervisor — `cloud-hypervisor/cloud-hypervisor`
- **What it is:** a Rust VMM on rust-vmm with a much richer device model than Firecracker: virtio-fs, qcow2 v3, vhost-user, VFIO (incl. iommufd, Grace-Blackwell SMMUv3), CPU/memory/device hotplug, virtio-mem, Windows guests, SEV-SNP, **nested virtualization in guests** (x86, and aarch64 FEAT_NV2 in v55), live migration (TLS-encrypted, postcopy), and snapshot/restore with userfaultfd demand paging (v52–v55, 2026) ([releases](https://github.com/cloud-hypervisor/cloud-hypervisor/releases)).
- **Cost:** a somewhat larger attack surface and boot time than Firecracker ([emirb, Mar 2026](https://emirb.github.io/blog/microvm-2026/)). Fork-from-snapshot at scale is less battle-tested than FC's **(unverified)**.
- **Integration:** REST API over UDS. There is an unofficial [`cloud-hypervisor-client`](https://crates.io/crates/cloud-hypervisor-client) crate (69k downloads). Kata uses it as a first-class hypervisor.
- **Health:** Apache-2.0 and BSD-3, 6.7k★, a major release about every 2 months (v55.0, 2026-11-19), multi-vendor maintainers (Intel origins, Microsoft, Ampere, ARM, etc. **(partially unverified)**).
- **Verdict:** the right **second machine class** when a customer needs GPU passthrough, `/dev/kvm` inside the computer, Windows, or live migration for persistent boxes. Design the node agent's VMM driver as an internal trait so CH can slot in.

### 3.4 libkrun, krunvm, microsandbox, smolvm
- **libkrun** ([libkrun/libkrun](https://github.com/libkrun/libkrun)) is a VMM-as-a-library with KVM/HVF/WHP backends and a C and Rust API. Networking is via **TSI** (socket impersonation over vsock, with no NIC) or virtio-net + passt/gvproxy. It supports virtio-fs and GPU via venus.
  - The README's caution: "The VM boundary does not restrict host resources exposed through devices", and TSI "uses the VMM's host network access". The VMM process *is* your security context, so you must jail it yourself, as BoxLite does.
  - `main` is libkrun 2.0 and **not backward compatible**. Latest 1.x is v1.19.8 (Nov 6). Upstream has no snapshots.
  - Red Hat-led; it powers `crun --runtime=krun` (Podman).
- **krunvm**: v0.2.7 (Aug 2026), a small CLI. Not a platform.
- **microsandbox** ([superradcompany/microsandbox](https://github.com/superradcompany/microsandbox), moved from zerocore-ai): Rust crate plus `msb` CLI, "no long-running daemon". It runs on its own libkrun fork `msb_krun`, which is where snapshot/fork lives ([issue](https://github.com/digdir/digdir-agents/issues/338)).
  - Full snapshots include RAM and processes, with **fork with CoW memory** and `--cow-mem` restore ([docs](https://docs.microsandbox.dev/sandboxes/snapshots)). Validated on Linux x86-64/KVM and macOS ARM64 ([PR #1569](https://github.com/superradcompany/microsandbox/pull/1569)).
  - Host allow-lists and secret injection. Beta, "breaking changes possible". Two dominant maintainers. 9.5k★, v0.8.5.
- **smolvm** ([smol-machines/smolvm](https://github.com/smol-machines/smolvm), new in Dec 2025, 7.4k★): Rust on libkrun.
  - `branch` (CoW children of a live machine), `checkpoint` (RAM+CPU+disk, portable), pause/resume.
  - Networking off by default, with host/CIDR allow-lists and credential placeholders. Packs machines as OCI artifacts.
  - Essentially one author (2,369 commits vs 72 for the next).
- **Verdict:** all three are "SQLite of VMs" designs optimized for one host or a laptop. They are good for a **macOS developer backend** and for agents running locally, and weaker as the base of a scheduled multi-tenant fleet. Reasons: libkrun's security model, userspace networking, single-maintainer risk, and pre-1.0 churn.

### 3.5 gVisor — `gvisor/gvisor`
- **Isolation:** a user-space application kernel (Sentry, Go) that implements Linux syscalls and makes about 53–68 host syscalls under seccomp ([emirb](https://emirb.github.io/blog/microvm-2026/)). It is weaker than a VM boundary (a Sentry bug plus a host kernel bug is the escape path) but has a long record in GKE Sandbox, Cloud Run gen1 and Modal.
- **No KVM required:** the **systrap** platform is now the main default; a KVM platform is optional. Works on x86_64 and arm64.
- **Performance:** ~150 ms cold boot. Checkpoint/restore can restore on a different host, but needs the same CPU features ([gVisor blog](https://gvisor.dev/blog/2026/11/12/checkpoint-restore/)). Syscall-heavy workloads (`npm install`, `cargo build`, git with many small files) are slower than in a VM. Plan for 1.2–2× on I/O-heavy builds **(unverified, workload-dependent)**.
- **Docker inside:** Docker-in-gVisor is supported (seccomp enforcement for it was removed in release-20261123.1) ([whatsnew](https://whatsnew.fyi/product/gvisor)). GPUs via nvproxy.
- **Integration:** an OCI runtime (`runsc`). Our node agent can invoke `runsc create/start/exec/checkpoint/restore` with an OCI bundle directly, with no containerd needed.
- **Health:** Apache-2.0, weekly releases. Google announced donating it to CNCF in Oct 2026 (reported in secondary sources, **unverified** primary).
- **Verdict:** **the no-KVM engine.** Ship it as the second engine in the node agent. Report its isolation tier honestly in the API so policy can say "tenant X requires `isolation >= microvm`".

### 3.6 Kata Containers
4.0 (Jul 2026) made the Rust `runtime-rs` the default. The hypervisors are QEMU, Cloud Hypervisor, Dragonball (built-in) and OpenVMM (4.1). Firecracker is not mentioned in 4.x notes **(unverified whether still supported)**. Docker is "only tested with QEMU". There is no user-facing checkpoint/fork. Oct 2026 brought a Dragonball guest-to-host OOB advisory (CVSS 6.4) ([releases](https://github.com/kata-containers/kata-containers/releases)). Kata is a *containerd/K8s* integration layer. Outside K8s it adds containerd, shims and guest-image management on top of a VMM we could drive directly. **Use it only in a future Kubernetes backend.**

### 3.7 Sysbox
Sysbox is a runc-compatible runtime giving "VM-like" containers (systemd, Docker inside) via user namespaces and syscall interception. It is a **shared kernel**. Docker-sponsored, v0.7.2 (2026-11-23) fixed CVE-2026-132634 and CVE-2026-138002 (path traversal, CVSS 7.1). The Enterprise Edition is deprecated, there were "state of the project" worries ([#979](https://github.com/nestybox/sysbox/issues/979)), and it broke on Ubuntu 26.04 until a Nov 2026 fix. Not acceptable for untrusted multi-tenant code.

### 3.8 Plain Docker/Podman/containerd, hardened
Rootless plus userns, seccomp, AppArmor/SELinux, read-only rootfs, dropped caps, no docker.sock. This is fine for *trusted* code. For LLM-driven arbitrary shell it is one kernel bug away from host compromise; eight container-escape CVEs in 2024–25 per [emirb](https://emirb.github.io/blog/microvm-2026/). Docker-in-container needs `--privileged` or Sysbox, which makes things worse. Use it only as a dev-mode backend.

### 3.9 crosvm and QEMU microvm
- **crosvm** (BSD-3, ChromeOS): solid Rust VMM with virtio-fs and GPU, but no tagged releases, product focus on ChromeOS/Android, and a CLI plus control socket only. No reason to pick it over FC or CH.
- **QEMU `microvm`**: the most features, the largest C attack surface, GPL. It is the only option that runs **without KVM at all (TCG)**, but too slow (roughly 5–20×, **unverified**) for agent workloads. Last resort.

### 3.10 Incus / LXD
Incus 7.0 LTS (May 2026, support to 2031) manages system containers, **OCI application containers** and QEMU VMs. It has clustering, ZFS/btrfs/Ceph storage, snapshots of running instances, live migration including with qcow2 snapshots, and near-live container migration (7.4) ([7.0 LTS](https://discuss.linuxcontainers.org/t/incus-7-0-lts-has-been-released/26641), [7.7](https://discuss.linuxcontainers.org/t/incus-7-7-has-been-released/27595)). It is a credible "pets" platform for **persistent dev boxes** with a mature REST API.

Against it:
- VMs boot in seconds, not ms
- containers are shared-kernel
- no fork-from-memory semantics for fleets
- the Rust client is a tiny auto-generated crate
- running an Incus cluster *and* our control plane means two schedulers

**LXD** is AGPL-3.0 (Canonical), so avoid it.

### 3.11 Kubernetes-based: agent-sandbox, KubeVirt, OpenKruise Agents
- **agent-sandbox** (kubernetes-sigs, v1.0.14, 2026-12-10, 4.9k★): CRDs `Sandbox`, `SandboxTemplate`, `SandboxClaim`, `SandboxWarmPool`. Pause/resume, persistent storage, Go/Python SDKs. Isolation is delegated to gVisor/Kata via RuntimeClass ([repo](https://github.com/kubernetes-sigs/agent-sandbox)).
- **OpenKruise Agents** adds hibernate/checkpoint (including GPU memory) and an **E2B-compatible API** on K8s ([repo](https://github.com/openkruise/agents)).
- **KubeVirt** v1.10.0 gives real VMs with snapshots and live migration but is heavy.
- **Verdict:** none of these fit "install a node agent on N plain hosts". They are the obvious basis for a *separate* `KubernetesBackend` when an enterprise insists on its own cluster.

### 3.12 Self-hostable agent-sandbox platforms
- **E2B runtime** ([e2b-dev/runtime](https://github.com/e2b-dev/runtime), Apache-2.0, Go). This is the most complete OSS implementation of what we want:
  - one Firecracker VM per sandbox in its own cgroup and netns
  - nftables domain allow/deny egress
  - templates as pre-booted memory+disk snapshots in object storage, with uffd lazy loading
  - pause that ships memory and disk diffs; resume preferring cache-warm nodes
  - idle auto-pause with wake-on-traffic
  - `envd` guest agent for process/fs/ports
  - **E2B Embed** single-host Docker Compose mode, plus Terraform for GCP/AWS/Azure and a K8s manifest

  Downsides: needs PostgreSQL, Redis, ClickHouse and object storage. It is a whole platform with its own control plane, not a node library. **Read it, borrow designs (template snapshots, diff-pause, envd protocol), but don't embed it.** If we want a "buy" path, run it as an opaque backend via its REST API.
- **Sandstorm** ([deeplethe/sandstorm](https://github.com/deeplethe/sandstorm), Rust, Apache-2.0, created May 2026, 5.7k★): master + node agents in one `sandstormd`, SQLite desired state, NAT-traversing nodes, per-node gateway that wakes sandboxes on traffic. **gVisor default, Firecracker optional per node.** Hot/frozen/snapshot/detached tiers. It is architecturally the closest thing to our node-agent design. Young, with one dominant author, and its benchmarks are partly single-sample.
- **OpenSandbox** (AAIF project, Alibaba origin, 18.5k★): Python lifecycle server targeting Docker, K8s, Kata, or "Fast Sandbox" (Firecracker + OverlayBD, 65 ms P50 create). Has an egress policy and Credential Vault. Overlaps our control plane, and production users are not listed.
- **Daytona**: went closed source in June 2026, and the repo was **archived on 2026-10-03** ([search summary](https://github.com/nightona-co/nightona)). The community AGPL fork Nightona has 31★. Avoid.
- **Arrakis**: Cloud Hypervisor with snapshot/backtracking, AGPL. **No commits since June 2025.**
- **OpenHands runtime**: Docker container running `agent-server`. The direct deployment mounts `docker.sock`, so it is not an isolation boundary ([docs](https://docs.openhands.dev/openhands/usage/sandboxes/overview)).
- **Modal-like / Morph-like / CodeSandbox-like**: no OSS equivalents of Modal (gVisor-based, closed), Morph Infinibranch (closed) or CodeSandbox (Firecracker memory-fork, closed). The OSS approximations of "branch a running computer" are microsandbox `fork`, smolvm `branch`, Sandstorm clones, and E2B snapshots.
- **Other 2026 entrants:** all are small and young, so treat them as idea sources.
  - PandaStack (Firecracker, 61★)
  - jasmine-sandbox, formerly "Warren" (Firecracker, XFS-reflink disks, 54★)
  - OpenDsec (AGPL, FC + containers + QEMU, E2B-compatible API, 16★)
- **Docker Sandboxes (`sbx`)**: microVM per agent with a private Docker Engine. Linux support came in v0.21 (Mar 2026). It is a single-user developer tool, not a fleet runtime ([guide](https://computingforgeeks.com/docker-sandboxes-sbx-ubuntu/)).

### 3.13 Hosts without KVM — options detail
| Approach | Isolation | Effort | Notes |
|---|---|---|---|
| Nested virt on the cloud VM | VM | Config only | GCP/Azure long-standing; AWS C8i/M8i/R8i since Feb 2026 (Intel only, no Graviton, no hibernation) ([InfoQ](https://www.infoq.com/news/2026/03/aws-ec2-nested-virtualization/)). ~3–10% CPU overhead; memory-heavy workloads suffer more **(unverified)**. |
| gVisor systrap | UK | Second engine in agent | Recommended fallback. |
| PVM host kernel | VM (shadow paging) | Custom out-of-tree kernel, x86 only | Works with unmodified FC/CH. Benchmark: build 1m10s on host vs 2m2s in a PVM guest ([Alex Ellis](https://blog.alexellis.io/how-to-run-firecracker-without-kvm-on-regular-cloud-vms/)). |
| Firecracker Nitro Sandboxes | Nitro hardware | AWS only | No snapshots or pause. |
| QEMU TCG | VM (emulated) | Easy | Too slow. |
| Hardened containers | CT | Easy | Not for untrusted multi-tenant. |

### 3.14 macOS developer story
Firecracker, CH and gVisor need a Linux host, so on a Mac they run inside a Linux VM (Lima, OrbStack, UTM, Apple `container`). Nested virtualization for that Linux VM on Apple Silicon M3+ with macOS 15+ is **(unverified in this pass)**. The libkrun family (BoxLite, microsandbox, smolvm) runs natively on Apple Silicon via HVF. That is the main reason to keep one of them as a `LocalBackend` behind the trait.

---

## 4. Proposed Rust trait shape: `ComputeBackend`

Design principles:
1. **Lifecycle is per-backend. Interaction is not.** Exec, PTY attach, file ops and port-forward go through *our* guest agent over a byte stream that each backend provides:
   - Firecracker: vsock
   - gVisor: a unix socket bind-mounted into the sandbox
   - AWS EC2: SSM session or an agent-initiated WebSocket
   - BoxLite: its exec API

   We implement the guest protocol once, and every backend only has to provide `connect_guest`.
2. **Capabilities are explicit.** Callers (scheduler, product features) check `caps()` instead of matching on backend type. For example, Nitro Sandboxes and Incus-VM can't fork from memory.
3. **"Stop" has modes.** Persistent computers can be stopped as *shutdown* (disk only), *suspend* (memory snapshot, fast resume) or *pause* (in RAM).
4. **Snapshots are first-class, portable references** carrying backend, engine version and CPU-compatibility metadata, so the scheduler places restores only on compatible hosts.

```rust
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use tokio::io::{AsyncRead, AsyncWrite};

// ---------- identities & specs ----------
#[derive(Clone, Debug, PartialEq, Eq, Hash)] pub struct ComputerId(pub String);
#[derive(Clone, Debug, PartialEq, Eq, Hash)] pub struct SnapshotId(pub String);

#[derive(Clone, Debug)]
pub struct ComputerSpec {
    pub image: ImageRef,                 // OCI ref pinned by digest, or a SnapshotRef to restore/fork
    pub resources: Resources,            // vcpus, memory_mib, disk_gib, (optional) gpu
    pub lifecycle: Lifecycle,            // Ephemeral { ttl } | Persistent { volume: VolumeSpec }
    pub network: NetworkPolicy,          // egress allow/deny (domains, CIDRs), inbound ports, bandwidth
    pub secrets: Vec<SecretBinding>,     // injected at egress proxy, never written into the guest when possible
    pub env: BTreeMap<String, String>,
    pub min_isolation: IsolationLevel,   // scheduler refuses backends/engines below this
    pub arch: Option<Arch>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub enum ImageRef { Oci { reference: String, digest: String }, Snapshot(SnapshotRef) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IsolationLevel { Container, UserspaceKernel, MicroVm, HardwareEnclave }

#[derive(Clone, Copy, Debug)] pub enum Arch { X86_64, Aarch64 }

// ---------- capabilities ----------
#[derive(Clone, Debug)]
pub struct BackendCapabilities {
    pub isolation: IsolationLevel,
    pub arches: Vec<Arch>,
    pub memory_snapshot: bool,     // suspend/resume with RAM
    pub disk_snapshot: bool,
    pub fork_running: bool,        // N clones of a live machine (CoW memory)
    pub pause_in_place: bool,
    pub live_resize: bool,         // virtio-mem / balloon / disk grow
    pub nested_virt_in_guest: bool,
    pub gpu: bool,
    pub docker_in_guest: bool,
    pub typical_cold_start: Duration,
    pub typical_resume: Option<Duration>,
}

// ---------- lifecycle ----------
#[derive(Clone, Copy, Debug)]
pub enum StopMode {
    Pause,     // vCPUs halted, RAM resident (fastest, holds memory)
    Suspend,   // memory+device state snapshotted to disk/object store, resources released
    Shutdown,  // guest shutdown; only the persistent volume survives
    Kill,      // immediate, for ephemeral/unhealthy machines
}

#[derive(Clone, Debug)]
pub struct SnapshotOptions { pub include_memory: bool, pub label: Option<String>, pub upload: bool }

#[derive(Clone, Debug)]
pub struct SnapshotRef {
    pub id: SnapshotId,
    pub backend: String,           // "firecracker", "gvisor", "aws-ec2", ...
    pub engine_version: String,    // restore only on matching engine (FC snapshot format bumps!)
    pub cpu_profile: String,       // CPU template / feature set required to restore
    pub arch: Arch,
    pub has_memory: bool,
    pub parent: Option<SnapshotId>, // diff chains
}

#[derive(Clone, Debug)]
pub enum ComputerState { Creating, Running, Paused, Suspended, Stopped, Destroyed, Failed(String) }

#[derive(Clone, Debug)]
pub struct ComputerInfo { pub id: ComputerId, pub state: ComputerState, pub node: Option<String>, pub caps: BackendCapabilities }

#[derive(Clone, Debug)]
pub enum BackendEvent { StateChanged(ComputerId, ComputerState), OomKilled(ComputerId), GuestAgentReady(ComputerId), NodeLost(String) }

// ---------- guest channel (one protocol, many transports) ----------
pub trait GuestStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> GuestStream for T {}

#[async_trait]
pub trait ComputeBackend: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn caps(&self) -> &BackendCapabilities;

    async fn create(&self, spec: ComputerSpec) -> Result<ComputerInfo, BackendError>; // allocate, don't boot
    async fn start(&self, id: &ComputerId) -> Result<(), BackendError>;               // boot or resume
    async fn stop(&self, id: &ComputerId, mode: StopMode) -> Result<(), BackendError>;
    async fn destroy(&self, id: &ComputerId) -> Result<(), BackendError>;             // idempotent

    async fn snapshot(&self, id: &ComputerId, opts: SnapshotOptions) -> Result<SnapshotRef, BackendError>;
    /// Create `count` new computers from a snapshot (restore when count == 1, fork when > 1).
    async fn restore(&self, snap: &SnapshotRef, overrides: ComputerSpec, count: u32)
        -> Result<Vec<ComputerInfo>, BackendError>;
    async fn delete_snapshot(&self, snap: &SnapshotId) -> Result<(), BackendError>;

    async fn resize(&self, id: &ComputerId, r: Resources) -> Result<(), BackendError> {
        Err(BackendError::Unsupported("resize"))
    }

    async fn inspect(&self, id: &ComputerId) -> Result<ComputerInfo, BackendError>;
    fn events(&self) -> BoxStream<'static, BackendEvent>;

    /// Raw, authenticated byte stream to the in-guest agent. Everything below is built on it.
    async fn connect_guest(&self, id: &ComputerId) -> Result<Box<dyn GuestStream>, BackendError>;

    /// Optional fast path when the backend can expose a guest port natively
    /// (e.g. TAP IP reachable from the node proxy, AWS private IP). Default: tunnel via guest agent.
    async fn expose_port(&self, id: &ComputerId, guest_port: u16) -> Result<Option<SocketAddr>, BackendError> {
        Ok(None)
    }
}

// ---------- uniform interaction layer, implemented once ----------
pub struct Computer<B: ComputeBackend> { backend: std::sync::Arc<B>, id: ComputerId }

pub struct ExecRequest { pub argv: Vec<String>, pub env: BTreeMap<String, String>, pub cwd: Option<String>,
                         pub user: Option<String>, pub stdin: bool, pub timeout: Option<Duration> }
pub enum ExecOutput { Stdout(Bytes), Stderr(Bytes), Exit(i32) }
pub struct PtyRequest { pub argv: Vec<String>, pub cols: u16, pub rows: u16, pub env: BTreeMap<String, String> }

impl<B: ComputeBackend> Computer<B> {
    pub async fn exec(&self, req: ExecRequest) -> Result<BoxStream<'static, ExecOutput>, BackendError> { todo!() }
    pub async fn attach(&self, req: PtyRequest) -> Result<PtySession, BackendError> { todo!() }   // resize + bidirectional bytes
    pub async fn port_forward(&self, guest_port: u16) -> Result<PortForward, BackendError> { todo!() } // expose_port or tunnel
    pub async fn put_file(&self, path: &str, data: BoxStream<'static, Bytes>) -> Result<(), BackendError> { todo!() }
    pub async fn get_file(&self, path: &str) -> Result<BoxStream<'static, Bytes>, BackendError> { todo!() }
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("unsupported: {0}")] Unsupported(&'static str),
    #[error("not found")] NotFound,
    #[error("capacity")] NoCapacity,
    #[error("incompatible snapshot: {0}")] IncompatibleSnapshot(String),
    #[error("transient: {0}")] Transient(String),   // retryable
    #[error(transparent)] Other(#[from] anyhow::Error),
}
// Elided for brevity: Resources, Lifecycle, VolumeSpec, NetworkPolicy, SecretBinding, PtySession, PortForward.
```

How the backends map:

| Op | Swarm / Firecracker | Swarm / gVisor | AWS (metal or C8i nested + FC) | AWS (EC2 instance per computer) | AWS Nitro Sandboxes (FC v1.18) |
|---|---|---|---|---|---|
| create | reflink rootfs from cached template, netns+TAP, jailer | OCI bundle + `runsc create` | same as swarm | `RunInstances` (stopped) | `PUT /enclave` config |
| start | boot, or `LoadSnapshot` + resume | `runsc start` / `restore` | same | `StartInstances` | `InstanceStart` |
| stop(Pause) | `PATCH /vm Paused` | `runsc pause` | same | ❌ | ❌ |
| stop(Suspend) | `CreateSnapshot` → upload diff, kill VMM | `runsc checkpoint` | same | EC2 hibernate | ❌ |
| snapshot | full/diff mem + disk reflink | checkpoint + rootfs overlay | same | EBS snapshot / AMI (disk only) | ❌ |
| restore(count>1) | N × LoadSnapshot (uffd, shared page cache) | N × `runsc restore` | same | N × launch from AMI | ❌ |
| connect_guest | vsock UDS | unix socket mount | vsock | SSM / agent WebSocket | vsock |

Persistent volumes on the swarm should be **node-local** in v1: XFS reflink or LVM-thin, with snapshot upload to S3-compatible storage for evacuation. If hosts fail, persistent boxes restore elsewhere from the last snapshot. Replicated block storage (Ceph RBD/NBD) is a later option.

---

## 5. Open questions for the product owner

1. **What share of target hosts lack KVM?** If it is significant, gVisor is a first-class engine, not a fallback. Then we must decide whether gVisor-isolated computers are acceptable for every tenant, or whether policy should block them for some.
2. **Is a swarm single-tenant (one customer's own hosts) or shared across customers?** For single-tenant customer swarms, gVisor (or even hardened containers for "trusted repo" modes) may be acceptable. For our own shared swarm, require microVMs.
3. **Do agents need `/dev/kvm` inside the computer** (Android emulators, running VMs, Firecracker-in-agent), **GPUs, or Windows guests?** If any of these is "yes", we need Cloud Hypervisor as a second VMM class, which is roughly 4–6 more engineer-weeks **(estimate)**.
4. **Persistent box durability:** is losing up to N minutes of work on host failure acceptable? That is node-local disk plus periodic snapshot upload. Or must disks be replicated (Ceph/NBD), which costs much more engineering and ops?
5. **Fork semantics:** do we need to fork *running* computers with memory (Morph/Devin-style "try 5 approaches"), or is disk-level fork plus fast boot enough? Memory fork forces homogeneous CPU pools per snapshot and pinned VMM versions.
6. **Egress policy granularity:** are domain allow-lists via an HTTPS proxy with SNI and secret injection enough, or do customers need full L7 inspection or audit logs (the 2026 Docker Sandboxes/AI-governance style)?
7. **Inbound access:** public preview URLs per port (wildcard DNS + TLS at our edge), or only authenticated tunnels through our control plane?
8. **Architecture mix:** is aarch64 a requirement on day one? Snapshots don't cross architectures, so mixed pools double the template-build and snapshot storage work.
9. **Local/macOS story:** should developers (or customers) be able to run computers on a Mac? If yes, we maintain a libkrun-family `LocalBackend` (BoxLite, microsandbox or smolvm). Which one is a separate bake-off.
10. **Licensing posture:** are AGPL components acceptable on customer-installed nodes (e.g. Nightona, OpenDsec, Coder)? The recommendation above uses only Apache-2.0, BSD and MIT components. QEMU (GPL) appears only as a non-recommended last resort.
11. **Buy vs build for v0:** would we accept running E2B's Apache-2.0 runtime as an opaque backend for a first release (Go stack, Postgres/Redis/ClickHouse/object storage on our side), and replace it with our own node agent later? Or is "customer installs one Rust binary per host" a hard requirement from day one?
12. **Customer host kernels:** may we require a minimum host kernel and distro (e.g. Linux ≥6.1, cgroups v2, XFS or btrfs for reflink)? A custom kernel would be needed for PVM.
