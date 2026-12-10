# Workstream 1: synchronization

Branch p30/ws-sync. First round 5d61d6cb; round 2 at the end of this file. Default behaviour unchanged.
M = measured (one frame unless said), E = estimate. Nothing here was run in the game.

## Verdict
The title's barriers are not the lever: nearly all are true dependencies. What larp itself adds, the wait for the copy/scatter queues, is the largest removable cost found (M 0.27-1.72 ms a frame, usually 0.6-0.8, country standing).

## Where 989 idles come from
M: two-frame trace, sync-queue go-idle 1053/990, async 15/9; stall on explicit WFI 46,651/0 cycles. ops-async-off.txt: 1,610 Barrier calls over ~2.2 frames (frame length inferred), i.e. ~730/frame; play log 819/frame.
E reconciliation (bundle origins cannot be read from the trace): ~700-800 title calls + larp ~58 (49.2 copy waits, 9 clamps) + ~47 ExecuteCommandLists boundaries + the rest (calls that make more than one idle, DLSS, ray tracing).

Of the 1,610 calls:
| what | count |
|---|---|
| first action after it touches a barriered resource (dependency) | 1,088 |
| untouched by what we can see, but bindless or raw address: unprovable | 206 |
| untouched, provable | 62 (~28/frame) |
| no action before the next barrier | 193 |
| first in a list | 61 |
compute>compute 972 of them; 930 segments hold exactly one command. The async-on capture is nearly identical.

Cost, E: 730-819 x 0.8-1.1 us (gpubench M per barrier after a dispatch) = 0.6-0.9 ms, mostly true dependencies. Provably droppable: ~0.02-0.03 ms.

Compute active on the graphics queue ~9.5 ms of 20.9 at ~8% warp occupancy (M, one frame): those dispatches are latency-bound. Serial dependency chains, not barrier scopes, hold them.

## Ranked causes
1. Copy/scatter queue wait, larp-added: M 0.27-1.72 ms/frame. Late submissions with such a wait cost ~0.25-0.3 ms each against ~0.06 without. Not all of it is recoverable: part hides CPU lateness.
2. "A submission not yet sent" between lists: M 1.3 ms. CPU; not this workstream.
3. Cross-queue waits with async on: M graphics stands 0.8-0.9 ms behind compute, 9.6 waits/frame, 7.3 of them the title's own. Ceiling for larp's 2.2: 0.8 ms, likely much less.
4. ExecuteCommandLists+Signal count: 47/frame with async, ~10 without; E 0.3-0.5 ms (gpubench 8-13 us each).
5. Title barriers: E 0.02-0.03 ms removable.

## Implemented (all off by default)
| switch | kind | what | why safe |
|---|---|---|---|
| LARP_SCATTER_UNCHAINED | Live | copy queue and heap scatter wait for each other only when they share a buffer | disjoint buffers; host queues still wait for both. Model test of random orders passes |
| LARP_HEAP_EARLY | Live | fed-heap copies known at the start of a submission go out then, not at its end | same lock, number, ticket order; lists still behind all. The takes hold every shard's lock, so no older copy is left for a later send |
| LARP_SIDE_QUEUES_HIGH | at start | copy and scatter queues high priority | scheduling only |
| LARP_QUEUE_PAIRS | diagnostic | logs which textures force larp's own cross-queue waits | reads only |
Basis: 2eb5533e. No larp-shader change; caches kept. larp-gpu tests: 532 pass, 49 ignored. LARP_HEAP_EARLY: see round 2; the hardware scatter test is among the ignored.

Cost to watch in LARP_HEAP_EARLY: two sends a submission instead of one, so more scatter lists and more CPU under the submission lock. It can lose.

## Test request
Async off, apps closed, standing spots (country, then city):
1. `LARP_CARD_TIMES=1 LARP_AB=LARP_SCATTER_UNCHAINED,LARP_HEAP_EARLY`, long enough for 2+ rounds. Compare "behind a wait for the copy queue" ms, "not yet sent" ms, GPU frame ms, preparing ms. Keep only if the frame time falls, not merely the wait.
2. If either wins: A-B-B-A launches adding LARP_SIDE_QUEUES_HIGH=1.
3. Async on (WORKERS=5, compute queue), LARP_QUEUE_PAIRS=1, one short run: the "queue pairs" lines decide design A.

## Next designs
A. (round 1) Subresource-precise Touch, if the pairs log shows disjoint mips or slices. Ceiling 0.8 ms.
B. Fewer send groups with async: end a group only at a write another queue waits on. E <=0.3-0.5 ms. Must keep each title value write's signal.
C. Pump the heap feed between submissions by submitted.try_lock(), if HEAP_EARLY wins.

## Rejected
- Merging back-to-back calls: 0.002 us each (M).
- ALL_SHADING to COMPUTE: same cost (M). Dropping the added COPY scope: 0.25 us each, <=0.03 ms (E).
- Batching card-copy waits: 6 adjacent of 48, <=0.05 ms (E).
- Buffer barriers instead of globals, split barriers: no measured gain to point to; larp has no provable gap to put a split in (930 one-command segments).
- Ping-pong reordering: 2-8 subchannel switches a frame (M), already negligible.
- Moving dispatches, or larp sending graphics-queue compute to async: heap-picked views make conflicts unprovable.

## Research
- NVIDIA barriers guide (developer.nvidia.com/blog/advanced-api-performance-barriers): batch, minimal scopes, split, avoid GENERIC_READ. larp batches already; measured here, scopes hardly matter on this card.
- NVIDIA async guide (.../advanced-api-performance-async-compute-and-overlap): WFI gaps that cannot be removed are what async compute fills; pair math-bound compute with shadow raster; avoid compute against compute where both idle. It also says queue priority should not be relied on, so expect little of SIDE_QUEUES_HIGH.
- D3D12 enhanced barrier spec (first half read): an ExecuteCommandLists boundary is a full sync and flush, globals cannot be split. Supports design B.
- DXVK: relaxedBarriers / relaxedGraphicsBarriers give speed for correctness, by its own comments. Excluded by our rules.

# Round 2: overlapping the compute chains

## Verdict: closed, not built
Interleaving chains that can be proved independent is worth at most 0.1-0.5 ms a frame (E), before the cost of doing it. The threshold was 1 ms.

Method: every dispatch of the captured frame (4,785 over two copies of the frame), its table views (card address ranges, textures, placed memory), constants and indirect-argument address; maximal runs of compute unbroken by a draw, copy, clear or wait for a value; dependency graph; critical path with unlimited look-ahead and unlimited card width, no cost. Scripts in the session scratchpad (par2.py, par3.py, slack.py).

| what counts as a dependency | levels/frame, today 617 | gain at 5 / 8 ms of title compute |
|---|---|---|
| conflicts we can see; everything unseen taken as independent (NOT safe; the upper bound) | 446 | 0.7 / 1.6 ms |
| also any title barrier naming a resource no earlier dispatch of the run visibly touches | 560 | 0.18 / 0.49 ms |
| also any title barrier naming a resource no later command of the list visibly touches | 595 | 0.07 / 0.20 ms |
| provable: also heap-picked views, which the capture does not show | fewer still | less |

Today's 617 counts segments of those runs, in the assumed two copies of the frame; earlier sections divided by 2.2. The async-on capture gives the same (616.5; 570; 603).

Why a bound and not a number: durations are measured (LARP_CARD_TIMES, mean of several reports) for 32 programs, 3.22 ms a frame. The other ~730 programs are below the report's cut. Their total is assumed: 8 ms all compute is the top (9.5 ms compute-active less DLSS 0.97 and structure builds 0.6), 5 ms a low guess. Each unmeasured segment then gets 0.003-0.009 ms. The upper bound's gain is almost all in those unmeasured ones.

Why the heavy chains do not yield: the next command after nearly every measured program touches what it wrote (slack.py: 0 dispatches and 0 draws between). The exception, 5a51983c (0.126 ms), has 83 dispatches of slack in its own list and no draw to hide behind.

The classified gather (915ed81e, 8bbcbda6, 776d835d, bc6ca78d ...): ~2.2 ms if all ran heavy at once. It already runs as ~25 dispatches with no barrier between them. Nothing to win.

Moving a chain to the compute queue: closed with the same evidence. No measured heavy chain has slack against graphics, the conflict proof is the same one that fails, and each move adds fences and submissions (8-13 us each, M).

What would reopen it: per-dispatch heap picks known at record time (the shader translator would have to log every heap index a program computes). Even then the first row caps it.

## Correction to finding 4
Compute latency-bound at 8% occupancy stands. The reading that it is a lever does not: it is real chains of small dependent dispatches. The way to shorten them is cheaper programs, not order.

## LARP_ASYNC_PASSES: removed
No proof found: the title's fences for those passes cannot be shown to cover them, and its makers leave the bits off. Reverted.

## LARP_HEAP_EARLY ordering
Claim: no send leaves behind a copy older than one it sends. A ticket is drawn and its copy queued under one hold of a shard's lock; the take holds every shard's lock, so it sees every ticket drawn so far. Two tests: early_takes_never_leave_an_older_copy_for_a_later_send (real threads, two sends a submission, the production lock and merge helpers) and a_take_of_one_shard_at_a_time_can_leave_an_older_copy (why the old take was not enough).
Not covered by a test: that lists still wait for both sends (Host::behind_copies, unchanged), and the card. One thing it does change: a copy may land earlier against the lists of the submission before, which no wait orders today either. The title wrote those bytes by then, as on the console.

## Research, round 2 (source read unless said)
- NVK (nvk_cmd_buffer.c): a barrier whose source writes shader data emits INVALIDATE_SHADER_CACHES, "also implicitly a WFI"; otherwise one WAIT_FOR_IDLE on the last-used subchannel. No scope makes a compute-to-compute write barrier cheaper than an idle. Agrees with the gpubench result that narrowing scopes gains nothing. (Open driver; NVIDIA's own may differ.)
- DXVK (dxvk_context.cpp): drops barriers by checking each draw's or dispatch's full bound resources against pending writes, and moves transfers and discards to an earlier command buffer when the resource is unused so far. It knows every binding; our title picks from a heap. The second idea is what HEAP_EARLY does.
- shadPS4 (vk_rasterizer.cpp, vk_runtime.cpp): same, one needs_barrier flag from tracked buffer ranges, one flush per dispatch. No reordering, no dispatch overlap beyond it.
- Xenia (d3d12_command_processor.cc): queues barriers and submits them in batches before the draw. Larp has this.
- RPCS3 (VKAsyncScheduler.cpp): its async scheduler is for texture streaming on the transfer family, not title compute. Its 'safe' mode uses semaphores.
- Ryujinx (BarrierBatch.cs, a mirror): batches barriers that have the same stage flags. Larp has this.
- vkd3d-proton (command.c): a UAV barrier on a buffer also flushes pending structure builds; it batches global barriers into one. I found no reordering of dispatches in the parts read.
- AMD (RDNA guide, gpuopen async article): barriers drain work; few submissions; small dispatches do better on the graphics queue than async; async lists must be big enough to pay for their fences. Points the same way as closing the move to async.
Nobody read reorders guest dispatches.

Round 2 build: dfd94855, larp.exe SHA-256 a51d7e38. larp-gpu tests: 534 pass, 49 ignored.
