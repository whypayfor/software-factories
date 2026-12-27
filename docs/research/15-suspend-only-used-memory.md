# 15: Writing only used memory on suspend

Research date: 2026-12-27. Written for issue #414 against revision `a2dd06a`. Everything in a table was measured on our own machine with Firecracker 1.18.0, the version `flake.nix` pins. Firecracker facts come from its documentation and source at tag `v1.18.0`, linked where used. The prototype was a throwaway script and is not in the repository.

## Summary

**Go, as long as every diff snapshot is checked before it is used.** A suspend can write only the memory in use without losing a byte.

1. Pause the guest and read its swapped pages back into memory.
2. After an earlier resume, also read the previous memory file into the page cache.
3. Ask Firecracker for a diff snapshot without dirty tracking, into a new file.
4. While the guest is still paused, check that the file holds every page the guest needs.
5. If anything is missing, delete the file and take today's full snapshot.

- **It writes far less.** A 2 GiB guest wrote 88 MiB fresh and 367 MiB after work, instead of 2,048 MiB. An 8 GiB guest wrote 268 MiB and about 755 MiB, instead of 8,192 MiB.
- **It is faster.** An 8 GiB suspend after work took about 6 s instead of 69 s, and a 2 GiB one about 6.5 s instead of 18 s.
- **Resume is not slower** beyond the noise of the disk.
- **The danger is real.** A plain diff snapshot of a swapped guest lost 111,689 of its 111,693 non-zero pages. Firecracker reported success, and the restored guest crashed.
- **The check caught every loss.** With memory being swapped out during the snapshot, 21 of 32 files were incomplete. The check rejected all 21 and accepted only the 11 that matched memory byte for byte.
- **The files stand alone.** Nothing is merged, so the previous file is still removed only after the new one is recorded.

**Biggest remaining risk: how often it falls back.** One of 16 undisturbed second or later suspends was rejected and wrote the full 8 GiB. No memory was lost, but nothing was saved either. See [Fallbacks](#fallbacks).

## How it was measured

- **Host:** the machine of [note 14](14-suspend-files-and-warm-clones.md), Linux 6.18.66. Swap is on (zram, then NVMe) and was more than half full. `ptrace_scope` is 1.
- **Disk:** snapshots and guest disks were on a hard disk (ext4) that other programs kept busy. Times are therefore much longer than in note 14, which used NVMe.
- **Guest:** the demo's images, 2 vCPUs, 10 GiB disk, free page reporting on, the same API calls as `backend.rs`.
- **Forcing swap:** each Firecracker ran in its own `systemd-run --user --scope`, and the script wrote to that cgroup's `memory.reclaim`. `/proc/<pid>/pagemap` confirmed which pages were swapped.
- **Two proofs of correctness:**
  - **From the host:** with the guest paused, every page of the file was compared with guest memory read through `/proc/<pid>/mem`. In two cases this read all of guest memory. In the rest it read the pages the process owned and expected the previous file, or zero, elsewhere.
  - **From the guest:** a program held 60 to 300 MiB in which every page had its own known content, plus 16 MiB on tmpfs, and recomputed every byte after the resume.
- **After work:** fill and free 1,100 MiB (3,000 MiB in the 8 GiB guest) and write 256 MiB to disk.
- **Limits:** at most two microVMs, an 8 GiB guest alone. Each script waited for load below 6 before its first guest; later resumes inside a script did not wait again, and load reached 6.8 by then.

## Does it lose memory?

Firecracker finds the pages to write with `mincore`, which does not count swapped pages. Its documentation says this mode "will only work _if swap is disabled_" ([docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#creating-diff-snapshots)).

First suspend after a boot, 2 GiB guest with 449 MiB in use, of which 114,897 pages were swapped out and 61 were not:

| Method | Pages the check found missing | Pages that really differed |
|---|---:|---:|
| **Control:** plain diff | 114,893 | **111,689** |
| Swapped pages read back first | 0 | 0 |
| The same, but 100 MiB reclaimed again before the snapshot | 25,624 | 22,856 |
| Plain diff, then copy the missing pages ourselves | 114,887, then 0 | 0 |
| Write the whole file ourselves | not applicable | 0 |

The check counts more pages than really differ because some missing pages were zero anyway.

**After a restore:**

- From the control's file, the guest crashed at once: both vCPUs shut down and Firecracker panicked in its vsock code.
- From the second row's file, all 76,800 pages were correct.

### The race with reclaim

A page can be swapped out between our read and Firecracker's `mincore`. We cannot prevent that without a cgroup per computer, so the design **detects** it:

- While the guest is paused, the set of pages it owns does not shrink because of swapping. A page only moves between "present" and "swapped", and `pagemap` shows both.
- Pages in the file are known from `SEEK_DATA` and `SEEK_HOLE`.
- So the check can run after the snapshot, with no timing window: every owned page must be in the file.

A second thread reclaimed 1 to 4 MiB every 4 ms during the snapshot, except in every fourth round:

| Suspend | Rounds | Complete, and identical to memory | Incomplete, and memory really lost | Check was wrong |
|---|---:|---:|---:|---:|
| First after boot | 16 | 7 | 9 | **0** |
| After a resume | 16 | 4 | 12 | **0** |

### Which file offset belongs to which page

The check must know where guest memory lies in the Firecracker process. `/proc/<pid>/maps` gives it:

- **After a resume** the mapping names the memory file and the offset. Memory that the guest has since freed appears as anonymous pieces in between.
- **After a boot, up to 3 GiB** it is one anonymous mapping of exactly the memory size.
- **After a boot, above 3 GiB** it is two regions, which the kernel merged into one mapping with the *second* region first.

That last layout is an assumption, not an interface. A wrong guess fails safely: with the regions swapped on purpose, the check reported 133,114 missing pages and as many unexpected ones. With the right order, all 2,097,152 pages of the 8 GiB guest matched.

## The candidates

| Candidate | Loses memory? | Writes | Verdict |
|---|---|---|---|
| **Read swapped pages back, diff, check, else full** | No | Used memory | **Build this.** Firecracker writes every byte, at one moment |
| Plain diff, then copy the missing pages ourselves | No in the test | Used memory | **No.** Copying happens after Firecracker saved its state, and it still handles vsock events while paused ([source](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/devices/virtio/vsock/event_handler.rs)) |
| Write the whole file ourselves | No in the test | Least: no zero pages (436 against 449 MiB) | **No.** Same window, for all memory. Firecracker also has no call for the state file alone. We got one only by giving a memory path that cannot be opened and ignoring the error |
| Dirty tracking from boot | No | Used **and freed** memory | **No.** See below |
| Keep computers out of swap (`MemorySwapMax=0`) | Not tested | Used memory | **No.** Idle computers could no longer be swapped, and it depends on how the node is started. The check would still be needed |
| Patch Firecracker to lock pages during the snapshot | Not tested | Used memory | **Not now.** Its source names this as the proper fix ([`mincore_bitmap`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/vm.rs#L796)). Worth asking upstream. We would have to maintain a patched binary |

That memory changes around a snapshot is not only theory. One page of an earlier, correct file differed from guest memory after later snapshots of the same paused guest. So two diffs must not be collected in one file either: a retry starts with a new file.

**Dirty tracking**, 1 GiB guest that had used and freed 400 MiB, with 60 MiB swapped out at most:

- The first file held **851 MiB**, although only 204 MiB was not zero.
- No page was lost, swapped or not.
- The second diff was 22 MiB, but alone it lacked 47,826 pages. It had to be merged into a copy of the previous file.
- Touching 400 MiB and compiling 60 C files showed no slowdown beyond noise (two boots each). That is too small a test to call it free.

## Second and later suspends

After a resume, the memory file is mapped `MAP_PRIVATE`. Pages the guest has not changed still belong to the previous file, so a plain diff has two gaps:

| 1 GiB guest, resumed, a third of its test pages rewritten | Missing: swapped | Missing: only in the previous file | Pages that really differed |
|---|---:|---:|---:|
| **Control:** swapped, previous file not cached | 23,982 | 8,898 | 31,493 |
| **Control:** swapped pages read back, previous file not cached | 0 | 9,068 | 7,960 |
| Both read first | 0 | 0 | 0 |

`mincore` counts a page of the mapped file as present when it is in the page cache. Reading the previous file first therefore makes Firecracker write those pages too, and the new file is complete.

- **No merging.** We deleted the previous file, resumed from the new one, and did it again for a third generation. Every byte was correct.
- **Our rule stays.** The new file has a new name, nothing writes to the previous one, and it is removed after the new one is recorded.
- **The price:** each suspend writes all used memory again, not only what changed. It also writes some empty pages of the previous file that are in the page cache; hole punching then frees them.

## After a node restart

A Firecracker process that was adopted is not our child:

| Action | Our child | Adopted, `ptrace_scope=1` |
|---|---|---|
| Read `/proc/<pid>/pagemap` and `maps`, so run the check | Yes | **Yes** |
| Read `/proc/<pid>/mem`, so bring swapped pages back | Yes | **No** (permission denied) |

- **Nothing swapped:** the diff worked, passed the check and resumed correctly.
- **20,498 pages swapped:** the check found 20,310 missing, the full snapshot was taken, and the guest was intact.

**The fallback is enough.** After the next resume the process is our child again, so it costs at most one full snapshot per computer and node restart. `PR_SET_PTRACER_ANY` set before starting Firecracker would lift the limit (tested), but it lets any process of the same user read guest memory. Not worth it.

## Cost against today

"Today" is a full snapshot and then hole punching. Both were taken from the same paused guest, the diff first. Two runs, separated by a slash; one value means one run.

| Guest | Memory file written today | Written with the diff | Less | Suspend today | Suspend with the diff |
|---|---:|---:|---:|---:|---:|
| 2 GiB, fresh | 2,048 / 2,048 MiB | **88 / 88 MiB** | 96% | 18.0 / 19.4 s | **1.3 / 2.3 s** |
| 2 GiB, after work | 2,048 / 2,048 MiB | **367 / 367 MiB** | 82% | 18.0 / 17.1 s | **6.6 / 6.4 s** |
| 8 GiB, fresh | not run | **268 MiB** | 97% | not run | **2.5 s** |
| 8 GiB, after work | 8,192 MiB | **765 / 744 MiB** | 91% | 69.2 s | **5.6 / 6.3 s** |

- Suspend times include the fsync and the hole punching. The diff also had to flush 220 to 324 MiB of the guest's own disk writes after work. The full snapshot, taken second, did not.
- For a fresh 8 GiB guest, "less" uses the 8,192 MiB that [note 14](14-suspend-files-and-warm-clones.md) measured twice.
- The steps we add are cheap: at most 13 ms for the check, and 3 to 12 ms to look for swapped pages when there are none. Reading 449 MiB back from swap took 1.0 s. Today's full snapshot has to read them back too.
- After hole punching, both methods keep the same size on disk.

**Second suspend**, after a cold resume and a little work:

| Guest | Memory file written | Suspend | Of which reading the previous file |
|---|---:|---:|---:|
| 2 GiB, fresh | 182 / 185 MiB | 2.5 / 1.6 s | 0.1 / 0.1 s |
| 2 GiB, after work | 445 / 459 MiB | 14.1 / 5.7 s | 2.7 / 1.8 s |
| 8 GiB, fresh | 301 MiB | 2.4 s | 0.5 s |
| 8 GiB, after work | 613 / 609 MiB | 7.8 / 7.7 s | 2.4 / 3.0 s |

**Resume to the first command**, in milliseconds:

| Guest | Today, cold | Diff, cold | Today, warm | Diff, warm |
|---|---:|---:|---:|---:|
| 2 GiB, fresh | 2,426 / 1,017 | 3,536 / 679 | 57 / 52 | 50 / 56 |
| 2 GiB, after work | 4,672 / 1,196 | 4,201 / 1,087 | 3,206 / 625 | 1,509 / 58 |
| 8 GiB, fresh | not run | 1,337 | not run | 57 |
| 8 GiB, after work | 1,963 | 1,764 / 1,345 | 1,273 | 752 / 1,437 |

"Warm" covers only the memory file. The large warm values probably come from the busy disk.

### Fallbacks

Sixteen second or later suspends ran without deliberate interference during the snapshot. Fifteen were complete. The sixteenth, on the 8 GiB guest, lacked 18,545 pages (72 MiB). All were unchanged pages of the previous file, although we had read that file about a second earlier.

- **It was safe.** The check rejected the diff, the full snapshot matched all 2,097,152 pages, and the guest was correct after the resume.
- **It was expensive.** 8,192 MiB written and 51 s.
- **The cause is not known.** The host may have evicted those pages. The write limit left no room to repeat it.
- **The remedy in the draft issue, not tested here:** copy such pages from the previous file. Unlike copying from guest memory this has no race, because that file never changes, and a page the guest has changed would show as owned and force the fallback.

## Killed at each step

512 MiB guest that had been resumed once, so its previous file was still in use. The script wrote its own small record at the same points as `suspend()`; the real node was not used.

| Killed | On disk | Result |
|---|---|---|
| Node, after the pause | Record `running`, previous file | Firecracker alive and paused; it continued, every byte correct |
| Node, during the diff | The same, plus a partial file | The same. The partial file is deleted |
| Node, after the diff, before the check | The same, plus an unchecked file | The same. The unchecked file is deleted, never loaded |
| Node, after the record | Record `suspended`, both files | The new file resumed, every byte correct |
| Node, after Firecracker was stopped | Record `suspended`, both files | The same |
| Firecracker, 0, 20 and 100 ms into the diff | Record `running`, a partial file (0, 61 and 165 MiB) | Memory is lost, as today. It booted from its disk each time, with a synced file intact |

Nothing here is worse than today. **One rule is new: the record is written only after the check has passed.**

## What "developer preview" means here

Firecracker says diff snapshots "are still in developer preview" while it works out how they fit with `guest_memfd` ([docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#developer-preview-status)). For us:

- **The feature may change or disappear.** We pin the version, and a refused diff can fall back to a full snapshot.
- **Loading is not affected.** The file has the same format as today's, and "diff snapshots of booted VMs [...] are immediately resumable". For later suspends we rely on `mincore` counting the page cache, which is kernel behaviour and not a promise by Firecracker. The check covers it.
- **We do not trust it.** The check decides, not Firecracker's answer.
- **`guest_memfd` could end it.** Guest memory might then no longer show in `/proc`. The check would fail and we would be back at full snapshots, with a warning in the log.

**No-go conditions.** Keep or return to full snapshots if:

- the check cannot run: `pagemap` is unreadable, or the memory layout is not one of the three above;
- the file system does not report holes in 4 KiB steps, because the check could then miss a gap. Only ext4 was tested;
- guest memory uses huge pages, which we do not use today;
- a Firecracker upgrade fails the gated swap test below;
- fallbacks turn out to be common in real use. They are safe, but each one writes a rejected diff and then the full memory.

## Draft issue

### firecracker: suspend with a checked diff snapshot

- **Scope.** In `suspend()`, after the pause:
  1. Read swapped pages through `/proc/<pid>/mem`. Being refused is not an error.
  2. If a memory file is mapped, read its data ranges.
  3. Ask for `SnapshotType::Diff` into the new file name.
  4. Check it: every page that `pagemap` shows as owned, present or swapped, must be data in the new file. So must every data page of the previous file that is still mapped and not owned. After a cold boot, no other page may be in the file.
  5. If only unchanged pages of the previous file are missing, copy them from that file, which never changes, and check again.
  6. If the check still fails or cannot run, or the diff is refused, delete the file and take a full snapshot as today.
  7. Only then write the record. Everything after that stays the same, including hole punching.

  Do the file work in blocking tasks. Log the method, the reason for a fallback, pages swapped, pages missing by kind, and bytes allocated. No option to turn it off, no merging, no dirty tracking. The node keeps reserving the full memory size, because of the fallback.
- **Files.** New `crates/sf-firecracker/src/guest_memory.rs` (layout, read back, check); `src/lib.rs`, `src/backend.rs`, `src/vm.rs` if the pid is not reachable; `tests/boot.rs`; `docs/architecture.md`. It needs no `unsafe` and no new dependency: `/proc` files are read with `read_at`, and `nix` already provides `lseek`.
- **Acceptance.**
  - A fresh 2 GiB computer's suspend writes under 300 MiB, measured with `scripts/measure-writes`.
  - A file that was not checked is never recorded or loaded.
  - Twenty suspend and resume rounds of a 2 GiB and an 8 GiB computer report how many needed pages from the previous file, and how many fell back and why.
- **Unit tests**, with made-up `maps` and `pagemap` data and temporary files:
  - one region, two merged regions, and a resumed layout with anonymous pieces give the right offsets;
  - an unknown layout is an error;
  - a swapped page missing from the file fails, as does a present page or a page of the previous file;
  - an unexpected page in a freshly booted guest's file fails;
  - a complete file passes.
- **Gated tests that prove no memory is lost.** A guest program holds pages with known, different content. Firecracker runs in its own user scope, and the test skips when `memory.reclaim` is not writable.
  - Swap the guest out and confirm it in `pagemap`; suspend, resume, and compare every byte.
  - The same after a resume, with pages changed and the previous file dropped from the page cache; then once more from the third file.
  - **Control:** a plain diff of the swapped guest must fail the check. If it ever passes, the test no longer proves anything.
  - Reclaim continuously during the suspend: whichever method was used, every byte is correct.
  - Adopt the computer in a second backend with pages swapped: it suspends and resumes correctly.
  - An 8 GiB computer, above the 3 GiB split.

## Not measured

- The node agent and control plane. The gated tests of #414 cover `FirecrackerBackend`; a fresh 2 GiB guest left a 68 MiB file.
- A second run of the fresh 8 GiB guest, and a full snapshot of it. The write limit was reached.
- What caused the one fallback after a resume, and how often it happens over many suspends.
- Real agent work, OpenCode running in the guest, and computers suspended for hours.
- Several computers suspending at once.
- File systems other than ext4, NVMe, aarch64, other kernels.
- A guest whose vsock is used by the host during the snapshot. The prototype closed its connections first.

**Writes.** The work wrote about 65 GB, above its limit of 60 GB. About 21 GB was a mistake in the script, which copied two sparse guest disks with their holes. The unexpected full snapshot described under [Fallbacks](#fallbacks) then went over the limit. A few GB of the total were swap writes to the NVMe.

## Sources

Firecracker at tag v1.18.0:

- [Snapshot support](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md): diff snapshots, `mincore` and swap, merging, developer preview
- Source: [`vstate/vm.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/vm.rs) (`mincore_bitmap`, `snapshot_memory_to_file`), [`vstate/memory.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/vstate/memory.rs) (`dump_dirty`, `discard_range`), [`persist.rs`](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/src/vmm/src/persist.rs) (the state file is written before memory)

Linux: [`mincore(2)`](https://man7.org/linux/man-pages/man2/mincore.2.html), [pagemap](https://docs.kernel.org/admin-guide/mm/pagemap.html), [Yama `ptrace_scope`](https://docs.kernel.org/admin-guide/LSM/Yama.html), [cgroup `memory.reclaim`](https://docs.kernel.org/admin-guide/cgroup-v2.html).

Our own: [09](09-recovery-and-suspend.md) for the suspend design, [14](14-suspend-files-and-warm-clones.md) for hole punching and the first diff numbers.
