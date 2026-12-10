# Start here: where the performance work stands (2026-12-10)

A performance fork of [larp](https://github.com/larpcity/larp) (GPL-3.0). Source only: no game files, no program.
Target: 60 FPS or better with frame generation off, same picture. Test machine: Ryzen 9 9950X3D, RTX 5090, 5120x1440 with DLSS Performance.

## Branches
| Branch | What it is |
|---|---|
| `main` | Newest test build's source: everything below. Experiments are off unless switched on |
| `l36-stable` | Source of L36, the build played day to day. Start it with `docs/p30/launch-l36.ps1` as `bin\launch.ps1` |

## Build
Rust (the version in `rust-toolchain.toml`), then `cargo build --release -p larp`; the program is `target\release\larp.exe`. Install it as larp's own docs describe, with your own copy of the game. A changed shader translator compiles its shaders again at first start.

## In `main` on top of larp
| Change | Switch | Result |
|---|---|---|
| Shader constant folding, wide loads | always on | +4% in one country view (50.3 to 52.4 FPS) |
| Shader "fit" change | always on | Looked slightly harmful; planned to be dropped |
| Compute lists on a real compute queue | `LARP_COMPUTE_QUEUE=1` with `LARP_SUBRENDER_WORKERS=5` | About even with async off; far better than async on a second direct queue |
| Uncapped frame interval, for measuring | `LARP_FRAME_INTERVAL_US=5000` | Measuring only |
| Heap pass on several threads | `LARP_HEAP_PASS_SPLIT=1` | Unproven; looked slower in a card-limited view |
| Copy queue waits only where needed | `LARP_SCATTER_UNCHAINED=1` | Unproven; no gain seen yet |
| Heap copies sent earlier | `LARP_HEAP_EARLY=1` | Unproven; slight gain seen, within noise |
| Threads over more cores | `LARP_CORES_SPREAD=1` | Unproven; less CPU time seen, within noise |
| Fence-wait against CPU-late counter | `LARP_CARD_LATE_LOG=1` | Measuring only |

## What is known
- In dense scenes (over 6,000 draws) play averaged 47 FPS: the card needs about 20 ms and then waits 4-6 ms on many frames because the CPU is late.
- Hitches over 33 ms come from dense scenes and aiming, not from turning the camera.
- The title's own barriers and reordering its compute work are worth almost nothing (workstream-sync.md).
- Standing views are card-limited, so CPU changes must be judged in dense play.

## Next
1. Cheaper shaders (workstream-shader.md): the main lever where the card is the limit.
2. Judge the CPU switches in dense play: `LARP_AB=LARP_X,LARP_Y` alternates live switches inside one session.
3. Retest the compute queue.

## Rules kept
One change at a time, each behind a switch; picture identical; no synchronization, ordering or lifetime removed for speed; Reflex's sleep stays on; only measured numbers reported.
