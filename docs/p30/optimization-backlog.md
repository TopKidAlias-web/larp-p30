# Optimization backlog

Ongoing. Every agent reads this and [PERFORMANCE_LEDGER.md](PERFORMANCE_LEDGER.md) before starting; only the lead edits it.
Milestones: 55, 60, 65, 70 FPS on one fixed route, image identical. Ms are per frame. Confidence is that the gain exists.
A rejected idea gets one line of why, and its owner takes the next one.

**Base for new code:** `p30/next` (b50fdc0f = L36 + the in-run tester). Worktrees: `development/next-gpu`, `next-cpu`, `next-mem`. L36 is never touched.

**In-run tester:** `static S: larp_core::live::Live = Live::new("LARP_X"); if S.on() {..}`. With `LARP_AB=LARP_X,LARP_Y`
one run alternates each switch off-on-on-off, 3 frame lines (~15 s) a phase, drops nothing itself: leave each phase's first line out.
Only for changes that are correct when flipped at any moment.

**Flip classes** (the operator requires that a toggle leave nothing behind). Every switch states one, with its reason:
*clean* = decided anew at each use, no state kept; *settles* = cached state that both sides rebuild in under 5 s; *sticky* = residency, placement, allocation
or cache contents outlive the flip. Only clean and settles go in `LARP_AB`. Sticky ones are tested by separate launches, A-B-B-A.

**How each item is worked:** exact code responsible, measured evidence, how others solve it (source-level comparison, link and file), adapt, build, benchmark,
check correctness, next. Work removed outright ranks above the same work made faster. Each owner keeps at least three live candidates.

| # | Item | Owner | Ceiling | Confidence | Feasible | Risk | State |
|---|---|---|---|---|---|---|---|
| 1 | Job threads may use the idle cores (`LARP_CORES_SPARE`) | CPU | 4.8 idle; expect 0-2 when CPU-limited | medium | built | low | ready to test |
| 2 | `State::bind` / `stage_lists` per-draw work | CPU | 1.4-2.1 on path, streaming | medium | yes | low-medium | to prototype |
| 3 | Optimised build of larp: LTO, PGO, native CPU target | CPU | unknown, all larp code | medium | yes | low | to check |
| 4 | Large pages for larp's and the title's hot memory (128 GB) | CPU | unknown | low | unknown | medium; may need a Windows privilege (user's call) | to study |
| 5 | 8 to 10 title job threads | CPU | 4.5 | low | unknown | high: per-worker arrays | to survey |
| 6 | Submit lists as they are prepared | CPU | ~1 (1.1 aiming) | medium | unknown | high | to study |
| 7 | Cost per draw on the card: redundant root arguments, state, views; mergeable neighbours | GPU | 1.0-1.1 per 1,000 draws is the whole draw-linked cost | low | unknown | medium | to prototype |
| 8 | larp's own full flushes and widened barriers | GPU | unknown | low | yes | medium-high | to count |
| 9 | Depth twins and their copies | GPU | 0.06-0.20 + compression | low | unknown | high | to study |
| 10 | Exact cheaper shader arithmetic (`LARP_HOST_FLOAT=3`) | GPU | 0.2-0.4 (E) | medium | built | rotates the shader cache | hold |
| 11 | Buffer objects sent whole per write (28 MB a frame): send changed bytes | Memory | unknown | low | yes | medium | to measure |
| 12 | Heap pass: fixed per-frame cloning of ~6,400 references | Memory | ~1 on its thread | medium | yes | low | to prototype |
| 13 | Streaming store held in RAM (46-50 GB store, 128 GB RAM) | Memory | hitches | medium | yes | low | to study |
| 14 | Pieces read in place (`LARP_PIECES_READ_IN_PLACE`) | Memory | ≤0.67 on one thread | medium | built | low | ready to test |
| 15 | Hot title functions replaced by faster exact ones | Research | title code is ~46% of CPU | low | unknown | medium | to find |

## Rejected

| Item | Why |
|---|---|
| Raise the 1 GB card-copy cap | does not bind |
| 8 workers + async compute | slot table overflows |
| Compression lost through resource flags | flags do not cost it |
| Variable-rate shading | title's switch never on; changes the image |
