# Workstream 3: CPU-to-GPU delivery

State: ws-cpu `3e056e61` (branch p30/ws-cpu, on p30/next-async `ab0d47c0`). Built: `development\ws-cpu\target\release\larp.exe`, SHA-256 `0cb91124...53f8eb`. larp-shader is unchanged from next-async: no cache rotation. Tests: larp-gpu 532, larp-hle 355, larp-core 39, larp-game 68, larp 86+8+3 passed. **Nothing has been run in the title; no gain below is measured here.**

## Findings (evidence: play1 log + frames.csv, 217 five-second windows; 120 "dense": >6000 draws, >17.6 ms)

1. **The wait is the CPU being late, not fences.** Earlier ETW splits of GPU idle: L29 9.44 ms late / 0.05 fence; L35 hold 0.23-0.28; L40 country 4.85 late, about 0.85 other; city k about 0.48. In play1, `not reached` copy fences add nothing once draws and pieces copies are in the regression: 0.15 [-0.05, 0.31]. So batching copies and finer copy ordering are not main levers (ceiling 0.3-0.85 ms).
   PresentMon GPUWait cannot tell the two apart. DxgKrnl queue packets can: idle with a wait packet queued = fence; idle with an empty queue = CPU late.
2. **Two regimes.** 40 of 120 dense windows have Reflex sleep under 1 ms: the title's pipeline is CPU-limited, idle about 4.2 of 23.9 ms. The other 80 have 2-5 ms of Reflex sleep and still 1.5-2 ms idle: CPU work saved there goes into the sleep and shows in live_ab.py's `cpu`, not in frame time.
3. **What tracks idle** (Spearman, dense): Reflex sleep -0.84, pipeline sets 0.82, preparing 0.81, heap pass 0.79, ExecuteIndirect 0.76, draws 0.73, pieces copies 0.72, root signatures 0.71, queue lists 0.69, not reached 0.68; ExecuteCommandLists calls -0.09, scatter sends -0.15. These move together (all scale with draws): correlation, not shares of the ms.
   CPU-limited windows: frame = 14.4 [13.3, 15.8] + 0.81 [0.67, 0.91] per 1000 draws + 1.03 [0.51, 1.82] per 100 pieces copies (R2 0.81). With `preparing`: coefficient 1.59 [1.37, 1.82]; above 1, so partly a proxy for streaming.
4. **Where the path runs** (L40 ETW, streaming drive): the title's eight job threads 16-19 of about 27 ms, all busy half the time; larp code 2.7-3.7; submit thread about 1.5. **Correction:** the "48% of job time on a shared core" from L40 c/c2 is inflated. Other processes used 3.2-3.6 cores there (largest: Windows Search, SearchIndexer.exe 0.60 and SearchProtocolHost.exe 0.46 cores; Discord 0.30). Windows with 0.9-1.7 cores of other processes (L35 c1/c2, L40 k/g) show 30-33%.
5. **NVIDIA's background shader compile uses 2-3 cores** in nearly every spike 16:33-16:36:50 (4-7 min into play1, new build's shaders). Effect on frame 0.37 [-0.05, 1.0] ms per core: not significant. Do not judge a switch in the minutes after a cache rotation.

## Ranked causes

| Cause | ms | Kind |
|---|---|---|
| Title jobs and recording on shared cores | up to 16-19 of path, recoverable part unknown | path measured (L40) |
| Recording imbalance, five threads | unknown; LARP_PHASE_LOG bounds it | - |
| Heap pass on one thread | 2-4.8 of one recording thread | measured length; on-path part unknown |
| Submit thread in the gap | about 1.5 | measured (L40) |
| Reflex just-in-time margin | up to 1.5-2 where it sleeps | hypothesis |
| Fences | 0.3-0.85 | measured |
| Value watcher's 0.5 ms sleep | unknown; now counted | - |

## Built, all off by default

| Switch | Does | Watch / risk |
|---|---|---|
| `LARP_PHASE_LOG=1` | Line per 300 frames: recording time, time with one or two threads at it, evenly-spread bound, heaviest phases | Takes a lock per phase; equal on both sides |
| `LARP_CORES_RECORDING_WIDE` | Threads on console processors 8-13 only may use all of the larger-cache CCD; masks only grow | May crowd audio (CPUs 10-11) |
| `LARP_CORES_SPARE` | Existing: job threads may use CPUs 28-31. Now turns by the same mechanism | CPUs 28-31 are the ones larp's background threads may use |
| `LARP_CORES_SPREAD` | SPARE and RECORDING_WIDE as one switch: jobs 12-31, recording 0-15. **The placement to test** | Audio's CPUs 10-11 are shared; same CPUs as DRIVER_THREADS_APART |
| `LARP_CARD_LATE_LOG=1` | Measurement: "card late" line, below | one extra thread per queue, woken at copy waits |
| `LARP_SEND_AS_PREPARED=report` | Measurement: cuts possible and ms they would gain | submit-thread time per large submission, so not in an A/B being judged |
| `LARP_HEAP_PASS_SPLIT` | Existing. Reviewed: sound (same slot locks as the serial look; pass waits for every part even on panic; picks still taken and put in order on the pass thread). Workers now at chain priority; `Picked: Send` checked by the compiler | three more busy threads; the device-removed check is skipped in split looks |
| `LARP_DRIVER_THREADS_APART` | "D3D Background Thread" affinity to CPUs 28-31; logs cores used | Driver's optimized shaders may come later. Do not run with SPARE: same CPUs |
| `LARP_VALUE_WATCH_FAST` | Watcher polls without sleeping for the first 2 ms of a stand. Line (needs spike log): stands, ms, ended by the watcher | one core busy while a queue stands |
| `LARP_REFLEX_PLAIN` | bUseMarkersToOptimize 0; **sleep before the tick stays** | "settles" class; may change latency |

## Phase order: rejected and removed

`LARP_PHASE_ORDER` (port-gellhorn c4dd2f2) is out of the code. The title gives the order jobs are begun in a meaning:

- Job constructor (title+0x55C_C030): job+0x24 = the unfinished jobs ahead of it (its rank). Rank <= 4 takes a page reservation from a five-entry table; above 4 it gets none. These compares are the "rank bounds" larp already patches for eight threads (`larp-game/src/subrender.rs`, `rank_bounds`).
- When a job ends (title+0x4DE_B5A0, called at +0x43C_461C) every later unfinished job's rank drops by one and may gain a reservation (+0x4DE_B640). When its list is sent (callback +0x50B_B3F0), unused budget passes to later jobs.
- With five threads taking first-in first-out, at most four earlier jobs are unfinished when one begins: **a running job always has rank <= 4**. A phase moved ahead of N queued jobs runs at rank above 4, with no reservation. That breaks a title invariant.
- A guard that keeps rank <= 4 allows a move only when fewer than five earlier jobs are unfinished, which is what first-in first-out already does: no gain left.
- What the original does *not* order: which of the five running jobs finishes first; serial phases (per-phase flag 0x80000000) are full barriers. So there may be no hang (port-gellhorn saw none), but the reservation break is not a rule we can show harmless.

## Placement on the 9950X3D (LARP_CORES=title, recording cache on)

| Threads | Console processors | Host CPUs | Busy (L35 c1) |
|---|---|---|---|
| 8 job threads | 0-7 | 12-27 (12-15 V-cache CCD, 16-27 other CCD) | 4.15 cores on 8 cores |
| recording (8 then) + 5 feeders + 1 | 8-12 | 0-9 (V-cache) | **4.92 cores on 5 cores** |
| audio | 13 | 10-11 | 0.44 |
| submit, render, driver, storage | unplaced | 75-95% on CCD1 | about 1 |
| nobody | - | 28-31 | helpers |

The crowded group is recording: 14 threads on five cores; 57-63% of their time shares a core (measured).

Model: every run interval of the trace placed again at its start, on an idle core of its mask if there was one, run lengths unchanged (`scratchpad\wscpu\place.py`). Share of time on a shared core, job / recording %. It does not model the speed-up, and Windows does worse than the model (measured 30-33 / 56-63 where the model says 17-20 / 60-64), so read differences only.

| Masks jobs / recording | L35 c1 | L35 aim | L40 k | L40 g | L40 c (other programs busy) |
|---|---|---|---|---|---|
| now 12-27 / 0-9 | 17/60 | 18/64 | 20/64 | 18/60 | 33/65 |
| SPARE 12-31 / 0-9 | 7/61 | 9/64 | 9/65 | 8/61 | 21/66 |
| RECORDING_WIDE 12-27 / 0-15 | 24/38 | 25/44 | 27/47 | 24/43 | 38/56 |
| **SPREAD 12-31 / 0-15** | **11/36** | **13/41** | **13/46** | **11/42** | **25/57** |
| full CCD split 16-31 / 0-15 | 17/30 | 18/34 | 19/39 | 17/34 | 33/48 |
| split + one ideal core per job | 17/31 | 18/34 | 18/39 | 16/35 | 31/49 |
| SPREAD, unplaced threads kept on 0-15 | 6/39 | 6/42 | 8/47 | 7/43 | 19/56 |

- **SPREAD** is the only one that helps both groups without moving a thread off a processor the title's mask gives it. The full split favours recording and leaves jobs unchanged.
- The last row beats SPREAD for jobs, but time with no free CPU rises (0.10 -> 0.24 cores in c1, 0.34 -> 1.30 in L40 c): rejected.
- Ideal-processor hints: within 2 points; not built.
- The frame-time gain is **unknown**. Cores shared less is not milliseconds. The traces had eight recording threads; with async on there are five, so the recording group is less crowded now.

## The "card late" counter (LARP_CARD_LATE_LOG=1)

At each frame line: frame ms; **nothing sent** (both host queues have run all they were sent: CPU late), split into submit thread preparing / title not submitting; **graphics at copies** and **at compute** (stood at a fence with work behind it). Read through fences by threads, so stands under some tens of microseconds are missed. A submission held for a title memory value counts as "nothing sent". Present and Reflex pacing also land in "nothing sent".
`python -I development\tools\analysis\ws\late_ab.py PLAY.log` gives on-minus-off of each column per LARP_AB switch.

## LARP_SEND_AS_PREPARED: design

**Built: report only.** Nothing is split. It counts where a cut passes the checks and how much earlier the first part could go, of that with the graphics queue idle. That idle figure is the ceiling. `crates/larp-gpu/src/host/sendprep.rs`, own code; the idea is vodka's.

**What would be split.** In `Host::submit` (`host.rs`), one title ExecuteCommandLists of n lists is prepared whole, then sent. Live version: at `queue::submit_cut`, call `execute_late` twice, on lists [0, j) and [j, n), in that order on the same queue.

**Ordering argument.**
1. D3D12: two calls in a row on one queue keep the order of one call. Nothing is removed; the submission lock spans each part, and the title's fence signal comes after its call returns, so after both.
2. Within larp, the second part is prepared while the first may run. That equals the title calling twice, which larp handles, except where the result could differ from today's single preparing. So a cut is allowed only if, for every list of the second part: no step reads, copies or refreshes what the first part's shaders, read-backs or bottom-of-pipe writes write; none refreshes a host copy that the first part's shaders write anywhere (`Shadow::update` leaves ranges being written alone); no CPU copy writes what the first part reads; no `Step::Run` and no setup sync; no list is named twice; and no flight already in the air meets any step (then nothing is planned on the card).
3. Not yet shown, so **not built live**:
   - Refresh dedupe is once a submission; a split refreshes a shared range twice. Same bytes only if the title does not write memory a pending call reads.
   - Texture and read-back copies beyond `Deferred::backs` (`texture_backs`, `readback_backs`, `copyback::behind`) are not in the write set.
   - Legacy resource states decay between calls. `send_groups` already makes such boundaries, but only after lists that end in a bottom-of-pipe write.
   - Two title threads on one queue could interleave between the parts; a per-queue lock is needed.

**Go / no-go:** build it if the report shows at least 0.5 ms a frame "with the graphics queue idle" in dense windows; else reject.

## Tests wanted (operator's own play, dense)

Baseline for all: `LARP_CARD_LATE_LOG=1`. One switch is on at a time, 60 s a block; 8+ kept blocks each. Not in the first 8 minutes after a cache rotation, and with other programs closed.

1. `LARP_AB=LARP_CORES_SPREAD,LARP_HEAP_PASS_SPLIT` + `LARP_PHASE_LOG=1` (about 20 min dense). SPREAD is expected to move "title not submitting"; HEAP_PASS_SPLIT too, less.
2. Any play, no A/B: `LARP_SEND_AS_PREPARED=report`, 3 minutes dense, for its line.
3. `LARP_AB=LARP_REFLEX_PLAIN,LARP_VALUE_WATCH_FAST`. Drop the latter if the "queues at memory values" line says under 0.1 ended by the watcher a frame.
4. Only after a cache rotation: `LARP_AB=LARP_DRIVER_THREADS_APART`; never with SPREAD or SPARE.

If SPREAD wins, then `LARP_AB=LARP_CORES_SPARE,LARP_CORES_RECORDING_WIDE` says which half.

## Rejected

Phase order (above). Batching copies and finer copy order as main levers (finding 1). Wake latency and cross-CCD handoffs; TitleSleep (not on path). Ten job threads (title's per-worker arrays unsurveyed). Driver background-work disable (needs developer mode). Full CCD split, ideal cores, unplaced threads on CCD0 (placement table).

## Research: how others submit

Read from source, part of each file only, through a summarising reader.

| Project | Design | For larp |
|---|---|---|
| vkd3d-proton (`libs/vkd3d/command.c`) | ExecuteCommandLists packs a record; one worker thread a queue (`d3d12_command_queue_submission_worker_main`) pops waits, signals and executes in order. Can stagger: merges command buffers to a cost threshold and submits them in pieces (`d3d12_command_queue_execute`) | Cheap for them: recording is done, submit is only vkQueueSubmit2. larp's expensive part is preparing, whose reads of title memory are tied to the call. Moving the whole call off the title's thread does not shorten the path unless that thread has other work; staggering = send-as-prepared |
| DXVK (`dxvk_cs.h`, `dxvk_queue.h`) | One CS thread runs recorded chunks in order (sequence numbers; at most 256 queued). A submit thread and a finish thread. 1.2 notes: submission thread and more frequent submits, to raise GPU use when CPU-bound | Supports splitting early; larp already has relay and lander threads for finishing |
| RPCS3 (`RSXOffload.cpp`) | One offload thread for memcpy and index work; counters `enqueued`/`processed`; `sync()` before anything that reads the result | Pattern for moving copies off the submit thread; larp's pieces and scatter threads already do this |
| Ryujinx (`ThreadedRenderer.cs`) | Renderer calls queued (10,000 entries) to one backend thread; at most one frame ahead; commit warning: the backend must never do a read that waits for itself | Same warning applies to a larp submit worker: `relay_wait` inside preparing |
| shadPS4 (`liverpool.cpp`, `vk_scheduler.cpp`) | One command-processor thread, coroutines a queue, round-robin; a WaitRegMem yields so other queues run. Submits on whichever thread flushes, under one mutex | larp's cutting lists at value waits (`submit_cut`) is the same idea |

None keeps preparing on one thread *and* waits to send until all is prepared; larp does, on the submit thread.

D3D12 guidance (search summaries): NVIDIA: do not record on the submitting thread, do not submit only at frame end. AMD: 5-10 submits a frame, 200-500 us of work in each. NVAPI documents bUseMarkersToOptimize only as allowing runtime optimisation.

Sources: https://github.com/HansKristian-Work/vkd3d-proton/blob/master/libs/vkd3d/command.c , https://github.com/doitsujin/dxvk/blob/master/src/dxvk/dxvk_cs.h , https://github.com/doitsujin/dxvk/blob/master/src/dxvk/dxvk_queue.h , https://github.com/doitsujin/dxvk/releases/tag/v1.2 , https://github.com/RPCS3/rpcs3/blob/master/rpcs3/Emu/RSX/RSXOffload.cpp , https://git.dawidpotocki.com/mirror/ryujinx/plain/Ryujinx.Graphics.GAL/Multithreading/ThreadedRenderer.cs?h=1.1.472 , https://github.com/shadps4-emu/shadPS4/blob/main/src/video_core/amdgpu/liverpool.cpp , https://github.com/shadps4-emu/shadPS4/blob/main/src/video_core/renderer_vulkan/vk_scheduler.cpp , https://developer.nvidia.com/dx12-dos-and-donts-updated , https://gpuopen.com/wp-content/uploads/2016/03/Practical_DX12_Programming_Model_and_Hardware_Capabilities.pdf , https://docs.nvidia.com/nvapi/struct__NV__SET__SLEEP__MODE__PARAMS.html
