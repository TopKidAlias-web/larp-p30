# Workstream 2: shader execution efficiency

Source of every number marked **M**: one Nsight frame (country view, 20.92 ms, trace `bench\trace\larp_2026_12_10_09_48_57.ngfx-gputrace`, whose export is BASE_UNLOCKED\*.xls; the 09:28 trace's export was overwritten by it), read offline with NVIDIA's own `ngfx-mcp` reader. One frame is one frame. **E** = estimate. **I** = inference.

## 1. What the 12% is
- NVML GPM metric 2 = SM utilisation: share of time the shader cores have at least one warp. Metric 3 = SM occupancy: resident warps / the 48 a core can hold. 12% is occupancy, not "the cores do 12% of their work".
- The frame agrees (M): 6.8 of 48 warps (14%); cores active 70%; 9.7 warps per active core; issue rate 15-17% of peak.

## 2. Which limit the data supports
Time by dominant warp type (24 us samples, M):

| | ms | warps of 48 | note |
|---|---|---|---|
| compute | 8.33 | 8 | 86 wait-idles/ms: barriers + small dispatches (446 of 740 last < 5 us) |
| mesh | 5.72 | 2.4 | 83% active, ~5 idles/ms: NOT barriers |
| pixel | 3.43 | 11.6 | 31% of issue peak, healthy |
| DLSS | 0.97 | | |
| nothing running | 2.16 | | |

Stall shares of all warp samples (M): memory/texture latency 39.6%, **waiting for instructions 18.7%**, fixed wait 14.6%, issuing 11.5%, math throttle 2.3%, barrier 1%.

Supported: (a) too few mesh groups resident (output memory); (b) instruction-cache misses from code size; (c) memory latency (global 183 cycles, texture path 462); (d) idling between small dispatches (workstream 1's).
Not supported: register file (max 37%), ALU throughput, ROP, memory bandwidth, shader barriers.

- **Mesh output memory (I, strong).** ISBE holds 37-41 KB per core in mesh phases with 2.4-4.8 mesh warps; about 14-16 KB a group = 128 vertices x 7 rows x 16 B. NVIDIA reserves it from the *declared* most, not from SetMeshOutputCounts: the method carries MAX_VERTEX/MAX_PRIMITIVE statically and the vertex count written "is unused" (https://docs.mesa3d.org/drivers/nvk/mesh_shading_notes.html; sizing advice https://developer.nvidia.com/blog/advanced-api-performance-mesh-shaders/). A 128-thread group needs 4 warps of 32.
- **Code size (M).** Programs over 8k native instructions (128 KB) hold 45.5% of samples and lose 29% of them to instruction fetch; programs under 4k lose 5-7%. Offenders: terrain mesh df4b2c7798c14c90 (9.8% of all samples, 10,128 native), a6a6702e5c2a8ba9 (6.9%, 7,456), foliage mesh adc5c689b0552cc2 (36,152), impostor trees 659fe9cae59dbd88 (3.45%, 16.5k, 41% fetch stall).

## 3. Is `fit` (7d1648a4) harmful, and why: yes
It makes the counts non-constant. That cannot shrink the static reservation, and `fold` requires constant counts, so every fitted program stays at 128 threads. The two hottest mesh programs (16.7% of samples) were unfolded in the trace for that reason.

## 4. Translation inefficiencies (terrain mesh DXIL, 10.8k instructions)
1,019 compares / 706 ors / 1,242 selects are legacy-multiply guards (0 x anything = 0): no cheaper exact form. Software half floats (18 ops a conversion) dominate the impostor trees: native FP16 cut 659fe9ca's DXIL by 66% (earlier measurement). 25% of instructions are lane-uniform but only ~260 sit outside divergent control: hoisting is small. Table constants are raw SRV loads, with an offset bound (UMin) on each: needed where the offset may be large (NVIDIA MMU fault), removable where it provably is not.

@@IMPL@@

## 6. Rejected
- Cheaper legacy multiply: not bit-exact.
- Removing raw-offset bounds generally: faults the card. Only provable ones go.
- Uniform hoisting in terrain: ~260 of 10.8k instructions.
- Reading driver SASS out of the trace file: NVIDIA obfuscates it; not attempted beyond the documented reader.

## 7. Missing counters (for the lead to collect)
A dense-city trace, each exported to its own directory (exports overwrite each other); Advanced metrics with ISBE/L1 detail; shader profiler on. Unidentified: compute shader index 1383 (2.1% of samples, 96% memory latency, bytecode not in the dump).
