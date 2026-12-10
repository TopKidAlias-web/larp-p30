# larp performance ledger

Shared record for every agent. **Read it before starting; only the lead edits it.** Agents write a report in
`development/tools/analysis/` and the lead moves verified facts here.
Labels: **M** measured, **C** read in code, **I** inferred, **E** estimate. Details of each run: PERFORMANCE_LOG.md.

## Reference

L36 = commit `7df7173e` in `development/research-larp`, installed exe SHA-256 `4d754969…`. Never rebuild over it,
edit its launch.ps1, or touch its caches. Work in a new worktree from 7df7173e, build a separate exe.
L36's own numbers come from a run with no recorders, so they are **not** comparable with recorded runs.
Run-to-run spread at equal draw count has been about 4–5 FPS (M): a single pair of runs cannot show a smaller gain.

## Runs

| Run | What changed | Result | Verdict |
|---|---|---|---|
| L29 → L35 (both recorded) | several | aim 41.0 → 49.4 FPS, 1% low 24.3 → 29.6 (M) | improved; split between changes unknown |
| L36 (unrecorded) | see PERFORMANCE_LOG.md | 51.8 FPS, 2.0 frames >34 ms/min, worst 39 ms (M) | best, reference |
| L37 | bundle incl. Reflex sleep off | choppy, quit early (user) | reverted; Reflex sleep suspected (I). Never disable it |
| L38 | bundle | 46.6 FPS, 10.7/min (M) | heavier route; causes not separated |
| L39 | bundle + FP16 + RT one notch | 46.3 FPS, 37.7/min (M) | reverted; cause unknown |
| L40 | FP16 off, countryside | 39.7 FPS, 165/min (M) | **invalid as a test of the build**: an Unreal compile ran during play (below) |

At matched 9–10k draws: L36 50.7, L38 48.1, L39 45.1, L40 39.7 (spoiled) FPS (M; L36 unrecorded).

## Measurement rules (evidence audit, 2026-12-10; report: evidence-audit-2026-12-10.md)

- **L40 was spoiled**: the trace shows UnrealBuildTool and its compilers running at 557-624 s (M, checked by the lead), 16 compilers using 16-19 of 32 threads at the peak. Another bad stretch, 04:00:00-04:00:28 UTC, is unexplained. Outside those, calm city ran 48.7 FPS at 10.8k draws, close to L36.
- Trace recording costs ~0.66 ms a frame, ~1-1.5 FPS (M for 60 s captures, 95% 0.15-1.05; carried over to the continuous trace, E).
- Two free-roam runs cannot prove under ~3 FPS (E). One launch with 8 alternating standing blocks: ~0.7 FPS (E). No mean-FPS change since L23 is proven.
- A streaming drive is slower than city at equal draws: ~3-4 ms more card time, ~2-3 ms card starvation. Seven windows of one run: indicative only (M).
- `shadow_soft_shadows` became medium (was high) during L40: the next run does not match L36 unless restored. (M)
- Before any run: no compilers or Codex builds, no agents, no leftover PresentMon session (one is live now), 0 cache misses.
- No switch has ever been measured alone. `LARP_SPIKE_MS` costs ~0.13 ms a frame. (M)

- L36 on 2026-12-10 08:02-08:08 UTC: median 39.5 FPS against 51.8 on 12-09, same exe. Agents were running, system commit at launch 38 GB against 24, frame generation toggled mid-run, other route. Cause unknown (M).

- **Clean L36 run, 2026-12-10 08:17-08:27 UTC** (no agents, no trace; Codex open but idle; `shadow_soft_shadows` still medium): median 42.8, worst 10% 36.2, lowest 33.3, 102 windows, card 95% busy (M). Card ms at equal draws 2.6-5.5 ms above the 12-09 L36 run in every bin, e.g. 9k draws 22.2 against 18.7. Power only ~273 W of 600 at that "busy", so much of it may be stalls (I).
- PCIe receive median 5.9 GB/s against ~2.7 of known larp uploads in the same run: ~3.2 GB/s unexplained (M/I). Between the stop rule (~1 GB/s over) and the Nsight rule (10+); system-wide, so other programs are in it.
- **Discord was encoding video on the card** after the run, two sessions (Discord.exe and discord_clips, which started 06:36 UTC, after the fast L36 run) (M). Suspected, not shown, as the cause of the slowdown; heap bytes per frame were also ~20% higher, so the scene was different too.

- **L36 with Discord, Edge and Codex closed, 08:30-08:37 UTC:** median 47.5 (was 42.8), worst 10% 42.1 (36.2), lowest 37.6 (33.3), >34 ms frames 57 (330, in a longer run); mean draws equal, 9,507 against 9,446 (M). Card ms lower by 2.4-4.7 in all bins with 4+ windows, back near the 12-09 L36. The three apps were closed together and the route was not fixed: Discord's encoding is the likeliest, not proven alone.
- PCIe receive rose to 6.4 GB/s (known uploads ~2.8), so those apps do not explain the extra ~3.6 GB/s (M/I). Open lead for Investigation 1; next: `LARP_MEM_LINES` run.

## Established facts

| Fact | Label |
|---|---|
| L35: frame 20.34 ms, GPU busy 18.74, GPU wait 1.60. "Busy" includes gaps and stalls; it is not shader time | M |
| L25 sampled (inflated): 21.2 ms card = 4.27 between lists, 0.95 DLSS, 0.73 RT builds, ~0.7 larp's own, ~14.5 remainder by subtraction; ~705 pipelines, heaviest 0.43 ms | M / remainder I |
| DLSS already at Performance (2560x720 → 5120x1440) | M |
| Native FP16 shaders are bit-identical; no gain shown | M |
| Card is PCIe 5 x16, BAR1 32 GB, CPU-mapped card memory supported; card memory ~9.3 GB of a 31.4 GB budget | M |
| Scatter (default on) replaced 13–24k copies costing 19–34% of the title's render thread | M |
| Scatter per frame: ~8 sends, ~9,000 parts, 28–37 MB, ~0.1 MB redundant, ~42 dispatches; spans ~1.1 ms but holds the graphics queue only 0.23–0.35 ms | M |
| Joining adjacent scatter parts saves ~6%; joining over gaps is unsafe (shaders write the heap) | M / C |

## Round 2 audits, 2026-12-10 (supersedes earlier estimates where they differ)

- **Memory: closed.** nvidia-smi's receive counter reads ~1.65-2.2x the bytes really sent (M, isolated calibration). Real unexplained traffic is ~11-15 MB a frame (E). Do not run the memory build; `LARP_CARD_LEAST_KB` is not justified.
- **GPU: no single structural fault found.** Resource flags do not cost compression (C). Draws fit at ~1.0-1.1 ms of card time per 1,000 (M, correlation). Barriers: ~800-950 calls a frame, ~1.1 globals a call after coalescing (M). Pixel cost against draw cost is undecided; test: upscaler Performance / Ultra Performance / Performance on one spot.
- **CPU:** in CPU-limited streaming windows the frame waits mainly on the title's 8 job threads (M, ~16 s of one L40 drive). Candidate: `LARP_CORES_SPARE=1`, built, never run; expected 0-2 ms when CPU-limited (E). Round 1's low ranking of placement looked only inside card idle gaps.
- **Validation:** cap, upload race, slot allocator and CPU ceilings confirmed. The "+3.5 ms card, +2.7 ms CPU" countryside split is NOT general: use 0-2 ms each side. App-closing gain real beyond draws (1.2-3.2 ms) but scene differences may explain ~60%; cause not proven. 47.5 against 51.8 is plausibly mostly scene.
- Run-to-run spread: use ~3 FPS for two free-roam runs.

## Investigation 1: memory residency

- 1 MB minimum: `shadow.rs:260` `CARD_LEAST`. 1 GB cap: `shadow.rs:263` `CARD_MOST`. Both used in `card_for` (`shadow.rs:300`). (C)
- They govern **only mirrored copies** of title buffers. The graphics heap, buffer objects, streamed pieces and GPU-owned copies are already in card memory and never pass through them. (C)
- A mirrored copy stays in PC memory when: under 1 MB; 1 GB or more; the compare pass cannot be made; past the 1 GB total; or past 80% of budget. (C)
- Raising residency is not free: each such copy adds staging, a compare pass, and (if shaders write it) a twin of equal size. Pulling small buffers in could cost more than the reads it saves. (C)
- The log's "host copies 1,025 MB" counts **all** copies, incl. the fed heap. It is **not** evidence the 1 GB cap binds. (C)
- Windows outside buffers are 0 alive in L36/L38/L40, so the 4 GB window limit is irrelevant. (M)
- Counters for small copies per frame, card copies, MB sent, compares and a full memory account already exist but print at debug level, which a release build drops. (C)
- **The 1 GB cap does not bind**: the 1,025-1,031 MB includes the 174 MB fed heap, so mirrored copies are at most ~911 MB (M + C; logged once a minute). Do not run 4/8/16 GB tests.
- Read straight from PC memory every frame for certain: only the scatter's sources, 30-38 MB (C). Unmeasured suspect: mirrored copies under 1 MB.
- Known uploads ~56-65 MB a frame, ~5% of the PCIe link (M/E).
- Race in L36 (C, Agent 2, not independently checked): a card copy is findable before it is listed for upload, so shaders could read zeros for one submission. Rare today; a lower minimum makes it common.
- Measurement build, not installed, never run: `research-larp-mem` p30/mem-counters 072d4ba2, exe 9cc4b4a1; `LARP_MEM_LINES`, `LARP_CARD_LEAST_KB`, `LARP_CARD_MOST_MB`. PCIe logger: `development/tools/pcie-log.ps1`.
- Residency gain: 0 to ~1 ms (weak E). **Deciding number:** PCIe receive in the world minus known uploads; under ~1 GB/s closes this.

## Investigation 2: async compute and recording workers

- The cause runs the other way from the directive: larp **turns async compute off when it raises workers from 5 to 8** (`apps/larp/src/subrender.rs`, the patch at title+0x19F4F78). (C)
- Reason: each recording thread needs a second context, and the title has 12 track slots for all contexts. (C, from the file's comment; the limit itself not yet checked in the title)
- "5 off" and "8 on" do not exist today. 5 off needs a small switch; 8 on needs the title's track slots extended. (C)
- The host "compute" queue is a second **DIRECT** queue, so async on is not real async compute. (C)
- Others' reports: 5 + async slower on 5080/4080/3050 (confounded, as the directive says); real compute queue prototype −4% to +1.4% on a 4090. (reported)

## GPU (Agent 1, agent1-gpu-2026-12-10.md; not independently validated)

- 12-slot limit confirmed in the title image (C). **8 workers + async: rejected** (needs 17 slots; overflow corrupts memory or crashes). 5 workers + async off is feasible with a one-byte patch.
- Async overlap as built: about 0 (I), both host queues are DIRECT. True compute queue: ceiling 1.95 ms on the programs listed (M, truncated list).
- L35 idle per frame: 1.79 ms (c1), 3.02 (c2); submission gaps 1.44 (1.01 without one 284 ms hitch) and 2.70; scatter hold 0.23-0.28 (M).
- GPU busy alone was 18.69 ms against 16.67 for 60 FPS: closing queue gaps alone cannot reach 60.
- Nsight: needs an isolated copy of the folder, Administrator, clocks unaltered; may not survive larp's hooks. Only if PCIe logging or the GPU question justifies it.

## CPU (Agent 3, cpu-audit-2026-12-10.md; not yet independently validated)

- Ceiling for all CPU work, from the recorded L35 trace: 1.26 ms/frame ordinary, 2.95 ms aiming (M). As FPS: 48.8 -> 52 and 44.6 -> 51 (E).
- Card waits in aiming: submit thread 1.13 ms, recording threads 0.93, render phases 0.35, wake-ups 0.05 (M). Cross-CCD wake-ups are not worth pursuing.
- `LARP_CORES=title` puts 13 hot threads on 5 V-cache cores; SMT siblings 66-70% busy (M). Placement alternative unproven.
- `LARP_PIECES_READ_IN_PLACE` is built, off, never run. Weapon raise: 0.3-0.6 ms realistic (E).
- CPU work alone cannot make the countryside match the city (I).

## Countryside vs city (l40-2026-12-09.md; not yet independently validated)

- Clean windows of L40: calm city 48.9 FPS, countryside drive 37.5 (M). Gap = ~+3.5 ms card time and ~+2.7 ms card waiting for the CPU. Fixing all CPU lateness: ~45-47 FPS (E).
- CPU-late time 4.8-4.9 ms/frame in the country against 1.1 in L38's city (M; different build and place). larp's own code on that path: ~2.0-2.2 ms against 0.37, spread thin; ~1.0-1.1 ms of it fixable at most (E).
- Safecopy vector copy: ceiling revised to ~0.3 ms (was 0.4-0.8).
- Unreal builds also overlapped 04:01:01-29 (M) and probably 03:59:50-04:00:23 (I).
- L39: NVIDIA's shader compiler used 2.76 cores at 03:47:11-17 (M); that it caused the hitches is not proven. Likely from the FP16 cache rotation (I).
- Earlier claim "the whole CPU slowed in L40" is withdrawn: it came from build windows.

## Do not repeat

| Tried | Result |
|---|---|
| Reflex sleep off | choppy run; forbidden |
| RT `PREFER_FAST_BUILD`, barrier coalescing, wave64 | neutral or worse in others' tests |
| FP16 to gain FPS | no gain shown, rotates the cache |
| Bundles of changes in one run | L37–L40: no change could be credited or blamed |

## Open candidates (none accepted)

| Candidate | Expected | Risk | State |
|---|---|---|---|
| Vector copy replacing `rep movsb` (`safecopy.rs`) | ~0.3 ms CPU (E, revised); nothing when card-bound | fault handler must accept an address range | offline test not done |
| Residency cap/minimum | unknown | see Investigation 1 | needs the read volume first |
| 8 workers + async | unknown | title structure patches | feasibility |

## Corrections

- "NVIDIA recompiling shaders caused L39", "the ~19 ms is nearly all game shaders", "stable 60 is impossible": all stated too strongly; none is established.
- Hotkey/focus fix is incomplete: focus loss recurred in L38 and L40 (M).

## 2026-12-10, 03:10-03:35 local: first unattended runs (test rig, not L36's folder)

Rig: `development\larp-run-mem\Larp`, p30/next b50fdc0f (L36 + the in-run tester, `LARP_AB` unset; exe b4fadfb4). L36's install is unchanged (4d754969). Standing still, clock fixed at 12:00. Driver scripts: `development\tools\bench\input.ps1`. Agent builds ran until about 03:17 and no number below is from before that.

| Spot | Render | Draws | Frame | FPS | Card busy |
|---|---|---|---|---|---|
| City bench | 2560x720 | ~9,440 | 18.1-18.7 ms | 53-55 | 97-99% |
| City bench | 1712x480 (diagnostic) | ~9,470 | 17.1-17.8 ms | 56-58 | 93-95% |
| Country (-5796, 1196) | 2560x720 | ~3,770 | 20.2-20.6 ms | 48.5-49.6 | 97-99% |
| Country (-5796, 1196) | 1712x480 (diagnostic) | ~3,790-3,890 | 18.2-18.5 ms | 54-55 | 99% |

Performance mode was restored after each. One order only (A then B), one spot each: sizes are indicative.

What this changes:
- **Standing still, both spots are card-limited.** CPU work cannot show there.
- **"About 1 ms per 1,000 draws" does not hold between places**: the country spot has 60% fewer draws and is 2 ms slower. The earlier "countryside penalty is not general" is withdrawn for this spot.
- **Most of the card time is not per-pixel**: 55% fewer pixels saves 1.1 ms (city) and 2.1 ms (country). The card draws ~295-305 W of its limit at 2.8 GHz. Reading: geometry and waiting, not shading (inferred).
- `LARP_CARD_TIMES` (1 frame in 8), country: 18.6-19.1 ms in ~1,280 kinds; the listed forty total ~11.6 ms, of which **mesh-shader draws 5.4-5.8 ms**. One pipeline (mesh df4b2c7798c14c90, pixel d9fcb8a4425fc59b) is 2.0-2.1 ms, a second (a6a6702e5c2a8ba9) 0.9-1.1. The other 7 ms is an unlisted tail.

Not usable: the city card-times run and the country line at 09:28:39 (the title's idle camera took over; the mouse does not hold it off).

**Candidate this points at:** upstream larp #5449, mesh shaders as one wave of 32. It edits `crates/larp-shader`, which the user has barred, so it waits for the user.

### Mesh-shader fold (larp #5449, p30/next-shader 17214c6d), test rig, standing still

The user lifted the larp-shader rule for the test copy. Launches alternated; frame time, all lines of each:

| Spot | Base | Fold |
|---|---|---|
| Country | 17.7-18.2, 18.5-18.7, 17.6-18.1 | 16.8-17.0, 18.1-18.7, 16.8-17.3 |
| City | 18.9-20.1, 18.0-19.1, 18.9-20.2 | 18.7-19.4, **22.4-23.2**, 18.9-19.8 |

Country about -0.8 ms (launches differ from each other by as much); city no change. Not accepted yet: one city launch ran at 44 FPS with the card 86% busy and 16,900 mesh groups against 9-11,000 in the others (heavier scene, or a CPU-side limit; unexplained).

Ruled out: empty indirect draws cost 0.003 us on the card (gpubench), so the ~8,700 indirect calls a frame are not the cost in themselves. A pipeline switch costs 0.1-0.2 us (~4,800 a frame in the city), a draining barrier ~0.8-1.6 us (~700 calls).

Found: `mesh_prologue` sets every group's outputs to the declared maxima (128/128) whatever it needs. Fix built: `fit_mesh_counts` on p30/next-fit. Terrain programs (df4b2c77, a6a6702e) take it; foliage programs really ask for 128 and get the fold.
