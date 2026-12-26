# 14: Smaller suspend files and warm snapshot clones

Research date: 2026-12-25. Written for issue #381 against revision `ec4c426`. Everything in a table was measured on our own machine with Firecracker 1.18.0, the version `flake.nix` pins. Firecracker facts come from its documentation and source at tag `v1.18.0`, linked where used. No real model was contacted.

## Summary

**Part 1, smaller suspend files: go.** After a suspend, punch holes in the memory file where it is zero.

- A 2 GiB computer's file drops from 2,048 MiB to about 464 MiB when nearly idle and 990 MiB after a heavy workload. An 8 GiB computer's drops from 8,192 MiB to 569 and 1,107 MiB.
- Resume does not get slower. The first command still answers in about 50 ms (warm) or 75 to 100 ms (cold).
- It adds about 0.25 s to a 2 GiB suspend and about 2 s to an 8 GiB one.
- It cannot damage a snapshot. Ten files whose punching was killed halfway were identical in content and all resumed.

**Compression: no-go.** zstd and lz4 make the file two to five times smaller again, but every resume must first write the whole file back. That turns a 50 ms resume into 0.2 to 1 s typically, and up to 4.4 s at worst.

**Part 2, warm clones: no-go.** Most of our cold boot is one needless wait, with a one-word fix.

- A cold boot takes 0.69 s from create to first command. 0.53 s of that is the guest kernel waiting for a keyboard that does not exist.
- Adding `i8042.dumbkbd` to the kernel arguments brings it to **0.18 s** in our real backend. Clean shutdown still works.
- A clone would save about 55 ms more, and nothing when the files are not in the page cache.
- Clones are also unsafe without a lot of work. Two clones of one base produced **identical** "random" bytes from OpenSSL in Python and in Node, 10 times out of 10.

**Build this:** the kernel argument, then hole punching, then disk accounting that charges the real file size. Draft issues are [at the end](#draft-issues).

## How it was measured

- **Host:** Intel Core i5-13500, 12 usable CPUs, 31 GiB RAM, NixOS, Linux 6.18.66, ext4 on NVMe. No reflink. Swap is on and was nearly full of other programs' memory. The host also runs the live demo and other services, so expect noise.
- **Guest:** the demo's images, copied. Kernel 6.1.194 (SHA-256 `bd5a9e38…`), `rootfs.ext4` (`b48cc87f…`), `agent.ext4` (`6416ada0…`, 3.28 GB). 2 vCPUs, 10 GiB disk, balloon with free page reporting on, as `backend.rs` sets it.
- **Driver:** a throwaway script that makes the same Firecracker API calls as `backend.rs` and speaks the guest protocol, polling every 1 to 2 ms. The main boot and resume numbers were repeated with the real `FirecrackerBackend` from a throwaway test.
- **Limits kept:** a VM started only with 1-minute load under 6 and at least 8 GiB available; at most 3 VMs; 8 GiB guests alone.
- **"Nearly idle":** booted, OpenCode started through `SessionStart` with a fake model, then 15 s of rest.
- **"After work":** the same, then a script that
  - fills and frees 1,100 MiB of memory (3,000 MiB in the 8 GiB guest), half random and half text, with a marker in every page;
  - writes, hashes and deletes 200 MiB (400 MiB) on tmpfs and 256 MiB on disk, keeping 128 MiB of it;
  - commits a git repository, compiles 60 C files and a Rust program, and runs a Node script;
  - rests 15 s.
- **Warm and cold:** warm means the snapshot files were in the page cache. Cold means they, the disk and the agent image were flushed and dropped with `posix_fadvise(DONTNEED)`; `mincore` confirmed 0 MiB cached for the memory file. The guest kernel and the Firecracker binary were not dropped.
- **First command:** from starting the Firecracker process (or starting to decompress) until `/bin/true` returned through the guest agent.
- **Agent answers:** the same, plus `SessionAttach`, which makes OpenCode answer a `session/list`. This is what a prompt waits for in the product.
- **Numbers:** p50 / maximum. 10 runs per row for 2 GiB and 5 for 8 GiB unless stated. That is too few for a p99, so none is given.

## Part 1: suspended memory files

### Why the file is full today

Firecracker writes every page of guest memory for a full snapshot, zero or not ([`snapshot_memory_to_file`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/vm.rs#L627)). [Report 09](09-recovery-and-suspend.md) left this as unsure; the answer is that no holes are left. The format is plain: the byte at offset N is guest memory at offset N, and a hole reads as zero. Firecracker checks only that the file is long enough ([`snapshot_file`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/memory.rs)). So punching holes needs no change on load.

### Do freed pages really read as zero?

Yes, almost all of them. The workload marked and freed about 281,600 pages in the 2 GiB guest. In the snapshot, 182 (maximum 340) still held the marker: 99.9% read as zero.

Two kinds of memory do not become zero:

- **Small free fragments.** The guest reports free memory in blocks of 2 MiB. Smaller free pieces keep their old content.
- **Page cache.** It is not free memory. After the workload it was about 610 MiB, most of what is left in the file.

### Size and suspend cost

| Guest | File today | Non-zero, so size after punching | zstd level 1 | zstd level 3 | lz4 (default) |
|---|---:|---:|---:|---:|---:|
| 2 GiB, nearly idle | 2,048 MiB | **464 / 478** | 115 / 116 | 106 / 107 | 165 / 167 |
| 2 GiB, after work | 2,048 MiB | **990 / 1,059** | 399 / 408 | 375 / 385 | 496 / 514 |
| 8 GiB, nearly idle | 8,192 MiB | **569 / 572** | 118 / 118 | 109 / 109 | 189 / 190 |
| 8 GiB, after work | 8,192 MiB | **1,107 / 1,162** | 402 / 405 | 379 / 382 | 512 / 526 |

Compression was done in 1 MiB blocks with two threads, skipping zero blocks. Punching works on 4 KiB pages, also with two threads.

| Extra step after the snapshot | 2 GiB idle | 2 GiB after work | 8 GiB idle | 8 GiB after work | CPU (2 GiB / 8 GiB after work, p50) |
|---|---:|---:|---:|---:|---:|
| Punch holes | 0.16 / 0.21 s | 0.16 / 0.25 s | 0.62 / 0.68 s | 0.68 / 0.99 s | 0.29 / 1.22 s |
| zstd level 1 | 0.54 / 0.73 s | 0.97 / 3.36 s | 1.89 / 2.17 s | 2.83 / 2.99 s | 1.73 / 3.22 s |
| zstd level 3 | 0.65 / 0.84 s | 1.49 / 3.88 s | 1.04 / 1.10 s | 3.24 / 3.38 s | 2.49 / 3.91 s |
| lz4 | 0.44 / 0.55 s | 0.88 / 3.87 s | 0.84 / 0.85 s | 2.63 / 2.84 s | 1.39 / 2.85 s |

Each step includes its own fsync. Every tool used about 21 MiB of memory.

**Temporary disk.** All of them start from the full file, so a suspend still needs the whole guest memory size free for a moment. Punching needs nothing more. Compression needs the compressed copy as well, and at resume needs room for the uncompressed copy next to it.

The whole suspend, measured separately by snapshotting the same paused VM in rotated order:

| Suspend method, after work | 2 GiB (10 runs) | 8 GiB (5 runs) |
|---|---:|---:|
| Today: full snapshot with fsync | 0.64 / 2.94 s | 8.77 / 12.09 s |
| Today, then punch | 0.87 / 6.27 s | 8.91 / 11.80 s |
| No fsync by Firecracker, punch, then fsync | 0.87 / 3.30 s | 7.05 / 10.17 s |
| No fsync by Firecracker, punch | 1.34 / 7.45 s | 6.77 / 8.75 s |

In this run punching itself took 0.25 / 0.48 s and 2.16 / 2.38 s. The spread is disk contention: the same step varies five-fold between runs. Three 2 GiB computers suspending together took 4.10 / 4.54 s today and 4.74 / 5.43 s with punching (5 rounds, 15 values each).

**Skipping fsync is not worth proposing.** It is safe in our design, because a host restart already discards every snapshot (`record::decide` compares the boot id). But it did not make suspends reliably faster.

### Does skipping the fsync write less? (added 2026-12-26, #405)

Barely, so it stays as it is. The idea was that Firecracker leaves the file in the page cache (`sync_snapshot_files: false`), we punch the zero pages, and only then fsync, so the zeros never reach the disk. The kernel does not wait that long. It starts writing well before Firecracker finishes, and it also writes whatever has been dirty for 30 s, which probably explains why 8 GiB saves nothing.

Measured with the real backend, both variants in one throwaway binary and in mirrored order (old, new, new, old), on a hard disk (ext4) that other programs kept busy: I/O pressure was 61% to 77% before every run. Bytes are the cgroup's `wbytes` after a `sync`. "After work" fills and frees 1,100 MiB (3,000 MiB in the 8 GiB guest) and writes 256 MiB to disk. Two runs each:

| Guest | Kept in the file | Written today | Written without Firecracker's fsync |
|---|---:|---:|---:|
| 2 GiB, fresh | 77 MiB | 2,048 / 2,049 MiB | 1,647 / 1,615 MiB |
| 2 GiB, after work | 344 to 421 MiB | 2,048 / 2,048 MiB | 1,854 / 1,737 MiB |
| 8 GiB, fresh | 183 MiB | 8,192 / 8,192 MiB | 8,192 / 8,192 MiB |
| 8 GiB, after work | 1,152 to 1,672 MiB | 8,218 / 8,192 MiB | 8,192 / 8,192 MiB |

- An 8 GiB computer saves nothing, a 2 GiB one 10% to 21%. In an earlier single run next to a full test suite, the 2 GiB guest wrote 1,455 MiB fresh and 1,887 MiB after work.
- Suspending the 2 GiB guest was faster without Firecracker's fsync (9.4 to 12.4 s against 12.2 to 30.0 s); the fresh 8 GiB one was slower (171 and 178 s against 143 and 87 s). The disk was too busy to conclude anything from that.
- Resume times show no difference between the variants beyond the noise of the disk.
- Punching while Firecracker writes does not work either. It writes memory in calls of up to 2 GiB, and on ext4 a punch waits until the current call returns.
- What could avoid most of the writes is a diff snapshot, which skips untouched pages (#414). It was not tried here, and it is a developer preview.
  - **With dirty page tracking from boot** it does not depend on swap. It costs the running guest some speed, and memory that was used and then freed is still written.
  - **Without tracking** it also skips freed memory and costs the guest nothing, but it misses swapped pages. While the VM is paused, those could be found in `/proc/<pid>/pagemap` and copied from `/proc/<pid>/mem`, but only for a Firecracker process the node started itself.
  - After a resume, both need the new pages merged into the previous file.

### Resume cost

First command answered, in milliseconds:

| File on disk | 2 GiB idle, cold | 2 GiB idle, warm | 2 GiB work, cold | 2 GiB work, warm | 8 GiB idle, cold | 8 GiB idle, warm | 8 GiB work, cold | 8 GiB work, warm |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Today | 71 / 86 | 52 / 74 | 74 / 85 | 47 / 78 | 98 / 129 | 53 / 66 | 75 / 87 | 42 / 46 |
| **Punched** | 73 / 138 | 46 / 74 | 80 / 197 | 48 / 61 | 98 / 127 | 52 / 58 | 76 / 77 | 48 / 51 |
| zstd level 1 | 295 / 1,393 | 255 / 3,311 | 699 / 4,431 | 535 / 3,561 | 298 / 306 | 280 / 294 | 659 / 944 | 506 / 729 |
| zstd level 3 | 299 / 443 | 259 / 373 | 959 / 2,656 | 631 / 1,463 | 301 / 308 | 284 / 292 | 662 / 1,352 | 547 / 587 |
| lz4 | 198 / 335 | 165 / 299 | 974 / 3,418 | 375 / 3,265 | 216 / 220 | 190 / 203 | 584 / 1,439 | 331 / 486 |

Agent answers, for the two that matter:

| File on disk | 2 GiB work, cold | 2 GiB work, warm | 8 GiB work, cold | 8 GiB work, warm |
|---|---:|---:|---:|---:|
| Today | 240 / 406 | 88 / 153 | 243 / 244 | 82 / 83 |
| **Punched** | 262 / 842 | 88 / 123 | 277 / 304 | 104 / 107 |

- After work, a cold agent answers 20 to 35 ms later at p50 from a punched file. Its data lies in about 40 to 120 pieces, so reading ahead probably helps less.
- Decompression uses 0.2 to 1.0 s of CPU on each resume. The multi-second maximums come from writing the uncompressed file back while the disk is busy.
- The real backend, with a fresh 2 GiB computer, resumed to the first command in 58 / 60 ms (9 runs).

### Better options looked for

| Option | Result | Verdict |
|---|---|---|
| **Diff snapshot of a freshly booted VM** | 0.38 / 1.38 s for 2 GiB (5 runs) and 0.48 / 0.53 s for 8 GiB (3 runs), and the file is already sparse: 1,054 and 1,145 MiB. For 8 GiB that is about 18 times faster than today | **Not safe here.** Without dirty tracking it asks `mincore` which pages exist, and swapped-out pages do not count, so "this mode of snapshot taking will only work _if swap is disabled_" ([docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#creating-diff-snapshots)). Our host swaps. The guest would silently lose memory. It is also a developer preview, and after a resume the file must be merged with the previous one |
| Decompress on demand through userfaultfd | Firecracker: `Error accessing /dev/userfaultfd: Permission denied` | **Not available.** It needs root to grant access to the device ([docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/handling-page-faults-on-snapshot-resume.md)). It also adds a process that hangs the VM if it dies |
| Drop the guest's page cache before suspending | 2 GiB after work: 713 / 837 MiB instead of about 1,029. With memory compaction as well: 502 / 510 MiB (3 runs) | **Not now.** It reaches into the guest, and the agent reads its files again after every resume. Worth revisiting if disk is still short |
| Guest option `init_on_free=1` (zero on free) | Turned free page reporting off: host memory went from 1,038 to 2,053 MiB | No |
| Guest option for smaller reporting blocks | Ignored; the driver sets 2 MiB itself | No |

### Failure and disk accounting

- **Killed while punching.** Ten copies were killed after 16 to 137 ms, when 1,002 to 2,020 MiB of the 2,048 were still allocated. All ten had 0 changed pages, resumed, and OpenCode answered. A half-punched file is a correct file that is larger than it could be.
- **Killed while compressing.** Not tested. It would need a temporary name, a rename and a clean-up rule. That is one more reason to skip it.
- **Disk full while writing the snapshot.** Firecracker returned an error naming `No space left on device`, and the VM ran on after a resume call. `suspend()` already deletes the partial files and resumes.
- **Restore-once and alternating files.** Unchanged. Punching happens inside `suspend()`, after `computer.json` says `suspended` and Firecracker is gone, and before `suspend()` returns. The node runs one command per computer at a time, so no resume can start meanwhile. The previous memory file is deleted first, as today.

**Admission (`not enough disk to suspend computer`).** The check must keep asking for the full memory size, because the file is full for a moment. Two things change:

1. **After the suspend, charge what the file really holds.** Today `disk_mib_for` (`crates/sf-node/src/dispatch.rs:303`) adds the full `memory_mib` for as long as the file exists. Without this change, hole punching frees disk that the node then refuses to use.
2. **Reserve the full size while the suspend runs.** Today nothing is reserved between the check (`dispatch.rs:1028`) and `mark_suspended`. Several computers suspending together can all pass the same check. The worst result is the disk-full case above, but smaller charges make it more likely.

## Part 2: warm clones

### Where cold boot time goes

p50 of 10 runs, 2 GiB, warm cache, fine polling:

| Step | Today | With `i8042.dumbkbd` |
|---|---:|---:|
| Copy `rootfs.ext4` (8 MiB of real data) | 4 ms | 4 ms |
| Grow it to 10 GiB with `resize2fs` | 12 ms | 13 ms |
| Start Firecracker and configure it | 4 ms | 4 ms |
| `InstanceStart` | 31 ms | 29 ms |
| Kernel, until it finds the keyboard controller | 26 ms | 28 ms |
| **Kernel waiting for the keyboard** | **526 ms** | **0.2 ms** |
| Kernel, until `/init` | 4 ms | 7 ms |
| `/init` until the agent image is mounted | 11 ms | 10 ms |
| First command, once the guest agent answers | 0.3 ms | 0.3 ms |
| **Create to first command** | **643 / 654 ms** | **118 / 127 ms** |

The steps do not add up exactly: guest times come from the guest's own clock, and starting the guest agent is only in the total.

Firecracker emulates a keyboard controller only so that Ctrl-Alt-Del can stop the guest. Linux sends the "keyboard" commands it never answers and waits. Firecracker documents arguments that skip this ([actions.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/api_requests/actions.md)). **Do not copy its full list.** I tried each step:

| Added arguments | Firecracker start to first command | Ctrl-Alt-Del |
|---|---:|---|
| none | 632 ms | exits in 32 ms |
| `i8042.noaux` | 619 ms | exits in 32 ms |
| `i8042.noaux i8042.nomux` | 618 ms | exits in 64 ms |
| **`i8042.dumbkbd`** | **101 ms** | **exits in 32 ms** |
| all four documented (`noaux nomux nopnp dumbkbd`) | 99 ms | **no exit in 5 s** |

One run each. With `nopnp` our kernel finds no controller, so `stop(Shutdown)` would always wait 5 s and then kill.

**In the real backend** (`create`, `start`, connect, run `/bin/true`; 9 runs after the first):

| | Create to first command | Clean shutdown |
|---|---:|---:|
| Today | 691 / 706 ms | 174 / 225 ms |
| With `i8042.dumbkbd` | **176 / 194 ms** | 177 / 183 ms |

The remaining 55 ms against the script is our own polling: `start` sleeps 20 ms between tries for the API and 50 ms for the guest. The first create of a node process took 1.8 to 2.5 s, because the backend hashes the 3.28 GB agent image then. `sf-node` hashes the same file at start-up, but into a different cache.

### Clones against the fixed cold boot

A clone here is a sparse copy of the base's disk plus a restore of one shared memory file, which Firecracker maps `MAP_PRIVATE`: clones share pages until they write. Three bases were tried: a bare guest; one where OpenCode had run once, so its files were in guest memory; and one with OpenCode running. 10 runs each, p50 / maximum in milliseconds.

| Start | First command, warm | First command, cold | Agent ready, warm | Agent ready, cold |
|---|---:|---:|---:|---:|
| Cold boot today | 643 / 654 | 651 / 657 | 1,797 / 2,062 | 1,799 / 1,880 |
| **Cold boot with `i8042.dumbkbd`** | **118 / 127** | **130 / 138** | **1,147 / 1,233** | **1,262 / 1,371** |
| Clone, bare guest | 62 / 70 | 124 / 130 | 1,195 / 1,252 | 1,348 / 1,395 |
| Clone, agent files in memory | 70 / 92 | 151 / 155 | 1,046 / 1,208 | 1,340 / 1,454 |
| Clone, agent already running | 81 / 92 | 159 / 164 | 131 / 148 | 344 / 354 |

"Agent ready" is `SessionStart` until `session.started`, or `SessionAttach` for the last row.

- **For computers, clones gain 55 ms warm and nothing cold.**
- **For agents, only a clone of a running agent gains anything real:** about 1 s. The other two gain at most 0.1 s and are slower when cold. After the fix, starting OpenCode is about 90% of the time.
- **That one cannot be used as it is.** OpenCode receives its gateway token, model and instructions in its environment when it starts (`crates/sf-guest/src/launch.rs`). I found the base's token in the clone's OpenCode processes. Using it would need an agent that takes its identity after starting.
- **Memory is the best argument for clones.** Three running agents used 1,445 MiB of host memory when booted and 694 MiB as clones. Clones share only what they have not written, so this shrinks as they work. It was measured 10 s after start.
- **Disk copies grow with the environment.** Without reflink, `cp` took 0.22 / 0.24 s for 1 GiB of real data and 0.72 / 1.02 s for 3 GiB when cached, and 0.74 / 0.76 s and 2.40 / 4.94 s when not (5 runs). A prepared environment pays this whether it is cloned or booted.

### Clone safety

Firecracker says that restoring the same state more than once is insecure unless the user makes everything unique again ([docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#snapshot-security-and-uniqueness)).

**The random number test.** Python and Node processes were started and used their generators once. The base was then snapshotted, and two clones ran at the same time and answered the same questions. 10 pairs:

| Source | The two clones gave |
|---|---|
| Kernel: `getrandom`, `/dev/urandom`, Python `secrets` and `uuid4` | Different, 10 of 10 |
| Python `ssl.RAND_bytes` (OpenSSL) | **Identical, 10 of 10** |
| Python `random` | **Identical, 10 of 10** |
| Node `crypto.randomBytes` (OpenSSL) | **Identical, 10 of 10** |
| Node `crypto.randomUUID` and `Math.random` | **Identical, 10 of 10** |

So clones do differ where the kernel is asked, and do not where a running process kept its own state. Identical OpenSSL output means identical TLS keys.

A loop calling `getrandom` across the snapshot shared at most one value between the clones, in 8 of 10 pairs. That value may have been drawn just before the snapshot, so this neither proves nor rules out the short window Firecracker describes, before the guest handles the new VMGenID ([random-for-clones.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/random-for-clones.md)).

**What must be unique or reset:**

| State | In a clone | Do we handle it today? |
|---|---|---|
| Kernel random generator | Reseeded: Firecracker writes a new VMGenID on load and our kernel has the driver | Yes |
| Random state in running processes | Copied. Shown above. `sf-guest` also uses such a generator, for goal file staging names (`goal_files.rs:184`) | **No.** The only safe rule is that nothing with its own generator may have run, or it must be restarted |
| vsock address (CID) | Always 3. Harmless: Firecracker carries vsock over a Unix socket per VM, so there is no shared address space | Yes |
| vsock socket paths | Stored in the snapshot. `vsock_override` replaces them; two clones ran side by side | In `api.rs`, but the backend always sends `None` |
| Disk path | Stored in the snapshot and **cannot be overridden**. It works if the base uses a relative path and each Firecracker runs in its own directory | **No.** We store absolute paths, so today's snapshots cannot be cloned |
| Guest link | Reset by the snapshot; the node connects again. `Hello` carries only versions, no identity | Yes |
| Guest agent's sessions, tokens and event buffers | Copied, in the memory of `sf-guest` | **No.** The base must never have had a session |
| Which computer is calling (gateway, egress, goal files) | Decided by the host socket, not by the guest | Yes |
| Gateway token and agent instructions | Copied into every clone if an agent ran in the base | **No** |
| Provider and GitHub secrets | Never in the guest | Yes |
| Node certificate authority | Same node, same certificate. Rewritten on each new guest link | Yes, on one node |
| Computer environment variables | Written when a session starts; an old value would remain until then | **No**, if the base had any |
| Goal file mount and its open files | Copied, with the base's goal state | **No.** Never mount before the base is taken |
| `/etc/gitconfig` for goals | Written when the computer reaches `Running` | Yes |
| Clock | Was within 15 ms of the host after 27 s, with `clock_realtime` | Yes |
| `machine-id` | Our image has none. An OCI image may | **No**, for OCI images |
| `boot_id` | Created on first read, so it differed in the test. Copied if anything read it in the base | **No** |
| Host name, disk UUID, memory layout | The same in every clone. The first two already are for every computer | Accept. A shared memory layout makes one leaked address useful in every clone |
| Network interface and addresses | We have none, so Firecracker's [clone networking](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/network-for-clones.md) does not apply | Yes |
| Open connections | Loopback connections stay open in every clone; vsock ones close | Only for OpenCode, through the check on attach |

**Boundary, if clones are ever built.** Same organisation, same environment build, same node, same computer size, and the same Firecracker, kernel and agent image. The base is made by a builder computer that never had a session, a secret, a mounted goal or a person's data. Never clone a computer someone has used.

### Failure and disk accounting for clones

- **Base file deleted while a clone runs:** safe. The clone kept working and OpenCode answered. The disk space returns only when the last clone exits.
- **Base file shortened while a clone runs:** the clone's Firecracker died. The file must never be written again.
- **Restore-once would not be relaxed.** Bases would be a separate kind of snapshot with their own directory. Suspended computers keep the rule.
- **Counting users of a base:** a hard link to the base file in each clone's directory is enough. Existing clean-up deletes the link, and the file system keeps the count. The node charges the base once.
- **Suspending a clone** writes a full file of its own, so it no longer needs the base.

## Decision

| Part | Decision | Why |
|---|---|---|
| Punch holes in suspend files | **Go** | 52% to 93% less disk, same resume time, safe to interrupt |
| Compress suspend files | **No-go** | Resume 2 to 13 times slower at p50, more temporary disk, more failure cases |
| Warm clones | **No-go** | 55 ms better than a one-word fix; identical random output; paths, tokens and mounts to redesign |
| `i8042.dumbkbd` | **Go, first** | Saves 0.5 s on every cold boot |

**Look at clones again when** host memory, not start time, limits how many agents run at once, or when environments need services that take long to start. The first step then is an agent that receives its token after starting. Starting OpenCode faster would help every session and needs no clones.

## Draft issues

### 1. firecracker: boot without waiting for a keyboard

- **Scope.** Add `i8042.dumbkbd` to `BOOT_ARGS` and `OCI_BOOT_ARGS`. Lower `API_POLL` and `GUEST_POLL` to 5 ms. Do not add `i8042.nopnp`. Suspended computers are not affected: they keep the arguments they booted with.
- **Files.** `crates/sf-firecracker/src/backend.rs`, `crates/sf-firecracker/tests/boot.rs`.
- **Tests.** Unit: both argument strings contain `i8042.dumbkbd` and not `i8042.nopnp`. Gated: `dmesg` in the guest shows `Run /init` before 0.3 s; `StopMode::Shutdown` exits in under 2 s, so it was not the 5 s kill.

### 2. firecracker: punch holes in suspended memory files

- **Scope.** After `suspend()` has written the record, killed Firecracker and removed the previous memory file, read the new file in 1 MiB blocks and punch every run of zero 4 KiB pages, keeping the size. One blocking task, one thread. An error is logged as a warning and the suspend still succeeds. Log the allocated size before and after. No option to turn it off.
- **Files.** New `crates/sf-firecracker/src/sparse.rs`; `src/lib.rs`, `src/backend.rs`, `tests/boot.rs`; `crates/sf-firecracker/Cargo.toml` (the `fs` feature of `nix`, already a dependency); `docs/architecture.md`.
- **Tests.** Unit, on a temporary file: data, zero and mixed pages keep the same content and size, and allocated bytes fall; a file with no zero pages is unchanged; a second pass changes nothing. Gated: a suspended 2 GiB computer's file is under half allocated, and the computer resumes with the same process and `/tmp` file; suspend, resume and suspend again works.

### 3. node: charge suspended computers for the disk they use

- **Contract change, needs approval.** `ComputeBackend` in `sf-compute` gains `suspended_bytes(id) -> BackendResult<Option<u64>>`, defaulting to `None`, which means "charge the full memory size".
- **Scope.** Reserve the full `memory_mib` when the suspend check passes. Replace it with the real size, rounded up to 1 MiB, when the suspend succeeds; release it when it fails. Keep that charge after a resume, while the file is mapped. Save it in the inventory as a new optional field, so an old inventory still loads and charges the full size.
- **Files.** `crates/sf-compute/src/lib.rs`, `crates/sf-firecracker/src/backend.rs`, `crates/sf-node/src/dispatch.rs`, `docs/architecture.md`.
- **Tests.** With the fake backend: a 2 GiB computer whose file uses 500 MiB lowers free disk by 500 MiB; two suspends at once with room for one full file give one success and one `not enough disk to suspend computer`; a failed suspend returns the reservation; an old inventory loads; a second suspend needs room for a full file beside the mapped one.
- **Depends on** 2.

### 4. node: hash the agent image before the first computer (optional)

- **Scope.** Fill the Firecracker backend's agent image digest at start-up, or share the digest `sf-node` already computes then. Saves about 2 s on the first computer after each node start.
- **Files.** `crates/sf-firecracker/src/backend.rs`, `crates/sf-node/src/main.rs`.
- **Tests.** Creating a computer after warming does not read the image again.

## Not measured

- Ten computers suspending at once with punching. The limit here was three VMs. [Report 08](08-scale-baseline.md) measured 26 s for ten without it.
- Real agent work with a real model. The workload is synthetic, so real files may be larger or smaller.
- Snapshots of a guest whose memory the host had swapped out. Swap use of every measured VM was 0.
- Punching with one thread. CPU time suggests about 0.3 s for 2 GiB and 1.2 to 1.7 s for 8 GiB.
- The random generators inside OpenCode itself (it runs on Bun) and inside `sf-guest`. The table's entry for `sf-guest` is from reading the code.
- Boot time from the control plane's `StartComputer` message. The backend numbers start at the node.
- OCI images, aarch64, other CPUs, and file systems with reflink.
- Whether 5 ms polling reaches the script's 118 ms. The script polled every 1 to 2 ms.

## Sources

Firecracker at tag v1.18.0:

- [Snapshot support](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md): full and diff snapshots, `mincore` and swap, immutable memory file, uniqueness
- [Entropy for clones](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/random-for-clones.md): VMGenID, the reseed window, `boot_id`
- [Page faults on resume](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/handling-page-faults-on-snapshot-resume.md): userfaultfd and its permissions
- [Network for clones](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/network-for-clones.md)
- [vsock](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md): Unix sockets and `vsock_override`
- [Ballooning](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/ballooning.md): free page reporting
- [Actions](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/api_requests/actions.md) and [kernel policy](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/kernel-policy.md): Ctrl-Alt-Del and the `i8042` arguments
- Source: [`vstate/vm.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/vm.rs), [`vstate/memory.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/memory.rs), [`persist.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/persist.rs), [`devices/acpi/vmgenid.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/devices/acpi/vmgenid.rs)

Our own: [08](08-scale-baseline.md) for earlier suspend numbers and free page reporting, [09](09-recovery-and-suspend.md) for the suspend design.
