//! What single commands cost on the card: timestamps around lists of many of
//! one command. Not for while the title runs.
//! `cargo run --release -p larp-gpu --example gpubench`

use std::mem::ManuallyDrop;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR};

const HLSL: &str = r#"
cbuffer U : register(b0) { uint4 u[4]; }
cbuffer A : register(b1) { float4 a[16]; }
cbuffer B : register(b2) { float4 b[16]; }
ByteAddressBuffer S : register(t0);
ByteAddressBuffer R : register(t1);
RWByteAddressBuffer W : register(u0);
Texture2D<float4> T : register(t2);
float4 vs(float3 p : POSITION, uint i : SV_VertexID) : SV_Position {
    return float4(p * a[0].x + b[1].xyz + asfloat(S.Load(u[0].x)) + u[3].w * 1e-30, 1);
}
float4 ps(float4 p : SV_Position) : SV_Target { return a[1] + b[VAR % 16] + asfloat(R.Load(u[1].x)) + VAR; }
float4 vfull(uint i : SV_VertexID) : SV_Position { return float4(float2(i & 1, i >> 1) * 4 - 1, 0.5, 1); }
float4 ptex(float4 p : SV_Position) : SV_Target { return T[uint2(p.xy)] * 0.5; }
[numthreads(8, 8, 1)]
void cs(uint3 i : SV_DispatchThreadID) { W.Store((i.x + i.y * 1024) * 4, i.x + u[0].x + W.Load(i.x * 4)); }
"#;

type List = ID3D12GraphicsCommandList;

unsafe fn compile(entry: &str, target: &str, var: u32) -> ID3DBlob {
    let (e, t) = (format!("{entry}\0"), format!("{target}\0"));
    let v = format!("{var}\0");
    let macros = [
        D3D_SHADER_MACRO { Name: PCSTR(c"VAR".as_ptr().cast()), Definition: PCSTR(v.as_ptr()) },
        D3D_SHADER_MACRO::default(),
    ];
    let (mut blob, mut err) = (None, None);
    let r = unsafe {
        D3DCompile(
            HLSL.as_ptr().cast(),
            HLSL.len(),
            None,
            Some(macros.as_ptr()),
            None,
            PCSTR(e.as_ptr()),
            PCSTR(t.as_ptr()),
            0,
            0,
            &mut blob,
            Some(&mut err),
        )
    };
    if let Err(e) = r {
        let said = err.map(|b| unsafe { std::ffi::CStr::from_ptr(b.GetBufferPointer().cast()) }.to_string_lossy().into_owned());
        panic!("{e}: {said:?}");
    }
    blob.unwrap()
}
fn code(b: &ID3DBlob) -> D3D12_SHADER_BYTECODE {
    unsafe { D3D12_SHADER_BYTECODE { pShaderBytecode: b.GetBufferPointer(), BytecodeLength: b.GetBufferSize() } }
}

struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: List,
    fence: ID3D12Fence,
    at: std::cell::Cell<u64>,
    stamps: ID3D12QueryHeap,
    back: ID3D12Resource,
    freq: f64,
}
impl Gpu {
    unsafe fn new() -> Gpu {
        unsafe {
            let mut d = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut d).unwrap();
            let device: ID3D12Device = d.unwrap();
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: List = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            list.Close().unwrap();
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut q = None;
            let heap = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 };
            device.CreateQueryHeap(&heap, &mut q).unwrap();
            let freq = queue.GetTimestampFrequency().unwrap() as f64;
            let back = buffer(&device, 4096, D3D12_HEAP_TYPE_READBACK, false);
            Gpu { device, queue, alloc, list, fence, at: 0.into(), stamps: q.unwrap(), back, freq }
        }
    }
    /// Milliseconds of card time for what `f` records.
    unsafe fn time(&self, f: &mut dyn FnMut(&List)) -> f64 {
        unsafe {
            self.alloc.Reset().unwrap();
            self.list.Reset(&self.alloc, None).unwrap();
            self.list.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            f(&self.list);
            self.list.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            self.list.ResolveQueryData(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &self.back, 0);
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast().unwrap())]);
            let v = self.at.get() + 1;
            self.at.set(v);
            self.queue.Signal(&self.fence, v).unwrap();
            while self.fence.GetCompletedValue() < v {
                std::hint::spin_loop();
            }
            self.device.GetDeviceRemovedReason().unwrap();
            let mut p = std::ptr::null_mut();
            self.back.Map(0, None, Some(&mut p)).unwrap();
            let t = std::slice::from_raw_parts(p.cast::<u64>(), 2);
            let ms = (t[1] - t[0]) as f64 / self.freq * 1e3;
            self.back.Unmap(0, None);
            ms
        }
    }
    unsafe fn report(&self, name: &str, n: u32, f: &mut dyn FnMut(&List)) -> f64 {
        let mut t: Vec<f64> = (0..25).map(|_| unsafe { self.time(f) }).skip(6).collect();
        t.sort_by(f64::total_cmp);
        let each = |ms: f64| ms * 1e3 / f64::from(n);
        println!("{name:<56} {:8.3} us ({:.3}-{:.3})", each(t[t.len() / 2]), each(t[2]), each(t[t.len() - 3]));
        each(t[t.len() / 2])
    }
}
unsafe fn buffer(d: &ID3D12Device, len: u64, heap: D3D12_HEAP_TYPE, uav: bool) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
        ..Default::default()
    };
    let state = match heap {
        D3D12_HEAP_TYPE_UPLOAD => D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_HEAP_TYPE_READBACK => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => D3D12_RESOURCE_STATE_COMMON,
    };
    let mut r = None;
    let heap = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
    unsafe { d.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.unwrap();
    r.unwrap()
}
unsafe fn root(d: &ID3D12Device, constants: u32) -> ID3D12RootSignature {
    let vis = D3D12_SHADER_VISIBILITY_ALL;
    let desc = |t, r| D3D12_ROOT_PARAMETER {
        ParameterType: t,
        Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: r, RegisterSpace: 0 } },
        ShaderVisibility: vis,
    };
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 2,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: constants },
            },
            ShaderVisibility: vis,
        },
        desc(D3D12_ROOT_PARAMETER_TYPE_CBV, 1),
        desc(D3D12_ROOT_PARAMETER_TYPE_CBV, 2),
        desc(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        desc(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
        desc(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
            },
            ShaderVisibility: vis,
        },
    ];
    let rs = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: 7,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    };
    unsafe {
        let mut blob = None;
        D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None).unwrap();
        let b = blob.unwrap();
        d.CreateRootSignature(0, std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize())).unwrap()
    }
}
unsafe fn pso(d: &ID3D12Device, root: &ID3D12RootSignature, vs: &ID3DBlob, ps: &ID3DBlob, depth: bool) -> ID3D12PipelineState {
    let el = [D3D12_INPUT_ELEMENT_DESC {
        SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
        Format: DXGI_FORMAT_R32G32B32_FLOAT,
        ..Default::default()
    }];
    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: ManuallyDrop::new(Some(root.clone())),
        VS: code(vs),
        PS: code(ps),
        SampleMask: u32::MAX,
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        },
        ..Default::default()
    };
    if depth {
        desc.DSVFormat = DXGI_FORMAT_D32_FLOAT;
        desc.DepthStencilState = D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: true.into(),
            DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
            DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            ..Default::default()
        };
        desc.InputLayout = D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: el.as_ptr(), NumElements: 1 };
    }
    desc.RTVFormats[0] = DXGI_FORMAT_R16G16B16A16_FLOAT;
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
    let p = unsafe { d.CreateGraphicsPipelineState(&desc) }.unwrap();
    drop(ManuallyDrop::into_inner(desc.pRootSignature));
    p
}
unsafe fn texture(d: &ID3D12Device, f: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS, layout: D3D12_BARRIER_LAYOUT) -> ID3D12Resource {
    let d10: ID3D12Device10 = d.cast().unwrap();
    let desc = D3D12_RESOURCE_DESC1 {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 2560,
        Height: 720,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: f,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let mut r = None;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    unsafe { d10.CreateCommittedResource3(&heap, D3D12_HEAP_FLAG_NONE, &desc, layout, None, None, None, &mut r) }.unwrap();
    r.unwrap()
}
#[repr(C)]
#[derive(Clone, Copy)]
struct G {
    sync: [u32; 2],
    access: [u32; 2],
}
fn g(s0: u32, s1: u32, a0: u32, a1: u32) -> G {
    G { sync: [s0, s1], access: [a0, a1] }
}
fn globals(g: &[G]) -> D3D12_BARRIER_GROUP {
    D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_GLOBAL,
        NumBarriers: g.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr().cast() },
    }
}
/// `s`: sync, access and layout, before and after.
unsafe fn tex(l: &ID3D12GraphicsCommandList7, r: &ID3D12Resource, before: [i32; 3], after: [i32; 3], extra: &[G]) {
    let b = D3D12_TEXTURE_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC(before[0]),
        SyncAfter: D3D12_BARRIER_SYNC(after[0]),
        AccessBefore: D3D12_BARRIER_ACCESS(before[1]),
        AccessAfter: D3D12_BARRIER_ACCESS(after[1]),
        LayoutBefore: D3D12_BARRIER_LAYOUT(before[2]),
        LayoutAfter: D3D12_BARRIER_LAYOUT(after[2]),
        pResource: unsafe { std::mem::transmute_copy(r) },
        Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE { IndexOrFirstMipLevel: u32::MAX, ..Default::default() },
        Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
    };
    let textures = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_TEXTURE,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: &b },
    };
    if extra.is_empty() {
        unsafe { l.Barrier(&[textures]) };
    } else {
        unsafe { l.Barrier(&[globals(extra), textures]) };
    }
}

fn main() {
    unsafe { run() }
}
unsafe fn run() {
    unsafe {
        let gpu = Gpu::new();
        let d = &gpu.device;
        let (r1, r2) = (root(d, 16), root(d, 24));
        let vs = compile("vs", "vs_5_1", 0);
        let vfull = compile("vfull", "vs_5_1", 0);
        let ptex = compile("ptex", "ps_5_1", 0);
        let pixels: Vec<_> = (0..32).map(|v| compile("ps", "ps_5_1", v)).collect();
        let p1: Vec<_> = pixels.iter().map(|p| pso(d, &r1, &vs, p, true)).collect();
        let p2: Vec<_> = pixels.iter().map(|p| pso(d, &r2, &vs, p, true)).collect();
        let pfull = pso(d, &r1, &vfull, &pixels[0], false);
        let pread = pso(d, &r1, &vfull, &ptex, false);
        let cs = compile("cs", "cs_5_1", 0);
        let cd = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: ManuallyDrop::new(Some(r1.clone())),
            CS: code(&cs),
            ..Default::default()
        };
        let pcs: ID3D12PipelineState = d.CreateComputePipelineState(&cd).unwrap();
        let hold: Vec<_> = (0..3).map(|_| buffer(d, 1 << 24, D3D12_HEAP_TYPE_DEFAULT, true)).collect();
        let a = [hold[0].GetGPUVirtualAddress(), hold[1].GetGPUVirtualAddress()];
        let uav = hold[2].GetGPUVirtualAddress();
        let up = buffer(d, 1 << 24, D3D12_HEAP_TYPE_UPLOAD, false);
        let upa = up.GetGPUVirtualAddress();
        let (w, h) = (2560, 720);
        let target = || {
            texture(d, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_BARRIER_LAYOUT_RENDER_TARGET)
        };
        let rt = [target(), target()];
        let depth =
            texture(d, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE);
        let heap = |t, n, f| -> ID3D12DescriptorHeap {
            d.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: t, NumDescriptors: n, Flags: f, NodeMask: 0 }).unwrap()
        };
        let rh = heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2, D3D12_DESCRIPTOR_HEAP_FLAG_NONE);
        let dh = heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE);
        let sh = heap(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4096, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE);
        let step = u64::from(d.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV));
        let rstep = d.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let rv = [0, 1].map(|i| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rh.GetCPUDescriptorHandleForHeapStart().ptr + i * rstep });
        let dv = dh.GetCPUDescriptorHandleForHeapStart();
        for i in 0..2 {
            d.CreateRenderTargetView(&rt[i], None, rv[i]);
        }
        for i in 0..4096usize {
            let at = sh.GetCPUDescriptorHandleForHeapStart().ptr + i * step as usize;
            d.CreateShaderResourceView(&rt[0], None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: at });
        }
        d.CreateDepthStencilView(&depth, None, dv);
        let gh = sh.GetGPUDescriptorHandleForHeapStart().ptr;
        let vb = |k: u32| D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: a[0] + u64::from(k & 4095) * 256,
            SizeInBytes: 65536,
            StrideInBytes: 12,
        };
        let ib = |k: u32| D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: a[1] + u64::from(k & 4095) * 256,
            SizeInBytes: 65536,
            Format: DXGI_FORMAT_R16_UINT,
        };
        let view = D3D12_VIEWPORT { Width: w as f32, Height: h as f32, MaxDepth: 1.0, ..Default::default() };
        let rect = [RECT { left: 0, top: 0, right: w, bottom: h }];
        let args = |l: &List| {
            l.SetGraphicsRoot32BitConstants(0, 16, [0u32; 16].as_ptr().cast(), 0);
            l.SetGraphicsRootConstantBufferView(1, upa);
            l.SetGraphicsRootConstantBufferView(2, upa + 4096);
            l.SetGraphicsRootShaderResourceView(3, a[0]);
            l.SetGraphicsRootShaderResourceView(4, a[1]);
            l.SetGraphicsRootUnorderedAccessView(5, uav);
            l.SetGraphicsRootDescriptorTable(6, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gh });
        };
        let start = |l: &List| {
            l.SetDescriptorHeaps(&[Some(sh.clone())]);
            l.SetGraphicsRootSignature(&r1);
            l.SetComputeRootSignature(&r1);
            l.SetComputeRoot32BitConstants(0, 16, [0u32; 16].as_ptr().cast(), 0);
            l.SetComputeRootUnorderedAccessView(5, uav);
            args(l);
            l.SetPipelineState(&p1[0]);
            l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            l.IASetVertexBuffers(0, Some(&[vb(0)]));
            l.IASetIndexBuffer(Some(&ib(0)));
            l.RSSetViewports(&[view]);
            l.RSSetScissorRects(&rect);
            l.OMSetRenderTargets(1, Some(&rv[0]), false, Some(&dv));
        };
        // Clocks up.
        for _ in 0..60 {
            gpu.time(&mut |l| {
                start(l);
                for _ in 0..20000 {
                    l.DrawIndexedInstanced(300, 1, 0, 0, 0);
                }
            });
        }
        let n = 10000u32;
        println!("== draws of 3 degenerate indices, before each:");
        let draws = |name: &str, f: &mut dyn FnMut(&List, u32)| {
            gpu.report(name, n, &mut |l| {
                start(l);
                for i in 0..n {
                    f(l, i);
                    l.DrawIndexedInstanced(3, 1, 0, 0, 0);
                }
            })
        };
        draws("nothing", &mut |_, _| {});
        draws("constants: 1 dword, changing", &mut |l, i| l.SetGraphicsRoot32BitConstant(0, i & 1, 12));
        draws("constants: 16 dwords, changing", &mut |l, i| {
            l.SetGraphicsRoot32BitConstants(0, 16, [i & 4; 16].as_ptr().cast(), 0)
        });
        draws("constants: 16 dwords, the same", &mut |l, _| {
            l.SetGraphicsRoot32BitConstants(0, 16, [0u32; 16].as_ptr().cast(), 0)
        });
        for (what, x, y, s) in [("upload, changing", upa, upa + 4096, 256), ("card, changing", a[0], a[1], 256), ("the same", upa, upa + 4096, 0)] {
            draws(&format!("2 root CBVs ({what})"), &mut |l, i| {
                l.SetGraphicsRootConstantBufferView(1, x + u64::from(i) * s);
                l.SetGraphicsRootConstantBufferView(2, y + u64::from(i) * s)
            });
        }
        for (what, s) in [("changing", 256), ("the same", 0)] {
            draws(&format!("2 root SRVs ({what})"), &mut |l, i| {
                l.SetGraphicsRootShaderResourceView(3, a[0] + u64::from(i) * s);
                l.SetGraphicsRootShaderResourceView(4, a[1] + u64::from(i) * s)
            });
        }
        draws("a table, changing", &mut |l, i| {
            l.SetGraphicsRootDescriptorTable(6, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gh + step * u64::from(i & 4095) })
        });
        draws("vertex buffer, changing", &mut |l, i| l.IASetVertexBuffers(0, Some(&[vb(i)])));
        draws("vertex buffer, the same", &mut |l, _| l.IASetVertexBuffers(0, Some(&[vb(0)])));
        draws("4 vertex buffers, changing", &mut |l, i| l.IASetVertexBuffers(0, Some(&[vb(i); 4])));
        draws("4 vertex buffers, the same", &mut |l, _| l.IASetVertexBuffers(0, Some(&[vb(0); 4])));
        draws("index buffer, changing", &mut |l, i| l.IASetIndexBuffer(Some(&ib(i))));
        draws("index buffer, the same", &mut |l, _| l.IASetIndexBuffer(Some(&ib(0))));
        draws("viewport and scissor, the same", &mut |l, _| {
            l.RSSetViewports(&[view]);
            l.RSSetScissorRects(&rect)
        });
        draws("viewport, changing", &mut |l, i| {
            l.RSSetViewports(&[D3D12_VIEWPORT { Width: 100.0 + (i & 7) as f32, ..view }])
        });
        draws("targets, the same", &mut |l, _| l.OMSetRenderTargets(1, Some(&rv[0]), false, Some(&dv)));
        draws("targets, changing", &mut |l, i| l.OMSetRenderTargets(1, Some(&rv[(i & 1) as usize]), false, Some(&dv)));
        draws("stencil reference, changing", &mut |l, i| l.OMSetStencilRef(i & 1));
        draws("root signature, the same", &mut |l, _| l.SetGraphicsRootSignature(&r1));
        draws("pipeline, the same", &mut |l, _| l.SetPipelineState(&p1[0]));
        draws("pipeline, 2 in turn", &mut |l, i| l.SetPipelineState(&p1[(i & 1) as usize]));
        draws("pipeline, 32 in turn", &mut |l, i| l.SetPipelineState(&p1[(i & 31) as usize]));
        draws("pipeline, 2 in turn, 16 dwords", &mut |l, i| {
            l.SetPipelineState(&p1[(i & 1) as usize]);
            l.SetGraphicsRoot32BitConstants(0, 16, [i & 4; 16].as_ptr().cast(), 0)
        });
        draws("pipeline, 2 in turn, every argument", &mut |l, i| {
            l.SetPipelineState(&p1[(i & 1) as usize]);
            args(l)
        });
        for k in [2, 32] {
            draws(&format!("pipeline and signature, {k} in turn, every argument"), &mut |l, i| {
                let (r, p) = if i & 1 == 0 { (&r1, &p1) } else { (&r2, &p2) };
                l.SetGraphicsRootSignature(r);
                l.SetPipelineState(&p[(i % k) as usize]);
                args(l)
            });
        }
        gpu.report("a draw of 0 instances, 1 dword", n, &mut |l| {
            start(l);
            for i in 0..n {
                l.SetGraphicsRoot32BitConstant(0, i & 1, 12);
                l.DrawIndexedInstanced(3, 0, 0, 0, 0);
            }
        });
        let mut sig: Option<ID3D12CommandSignature> = None;
        let ad = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED, ..Default::default() };
        let sd = D3D12_COMMAND_SIGNATURE_DESC { ByteStride: 20, NumArgumentDescs: 1, pArgumentDescs: &ad, NodeMask: 0 };
        d.CreateCommandSignature(&sd, None, &mut sig).unwrap();
        let sig = sig.unwrap();
        gpu.report("indirect draw, record of zeros, 1 dword", n, &mut |l| {
            start(l);
            for i in 0..n {
                l.SetGraphicsRoot32BitConstant(0, i & 1, 12);
                l.ExecuteIndirect(&sig, 1, &hold[1], 0, None, 0);
            }
        });
        gpu.report("indirect draw, zeros, 64 a call: each record", n / 100 * 64, &mut |l| {
            start(l);
            for _ in 0..n / 100 {
                l.ExecuteIndirect(&sig, 64, &hold[1], 0, None, 0);
            }
        });

        // Barriers.
        let m = 1000u32;
        const ALL: u32 = 1;
        const PX: u32 = 0x10;
        const CS: u32 = 0x80;
        const CP: u32 = 0x200;
        const XI: u32 = 0x800;
        const SH: u32 = 0x1000;
        const NP: u32 = 0x2000;
        let (u, s) = (0x10, 0x80);
        let full = g(ALL, ALL, 0, 0);
        let kinds: Vec<(&str, Vec<G>)> = vec![
            ("none", vec![]),
            ("ALL/any > ALL/any", vec![full]),
            ("ALL/any > ALL/any, twice in a call", vec![full, full]),
            ("ALL/any > COPY/any", vec![g(ALL, CP, 0, 0)]),
            ("COPY/src+dst > ALL/any", vec![g(CP, ALL, 0xc00, 0)]),
            ("COPY/dst > ALL_SHADING/srv", vec![g(CP, SH, 0x400, s)]),
            ("COPY/dst > COMPUTE/srv", vec![g(CP, CS, 0x400, s)]),
            ("COMPUTE/uav > COMPUTE/uav", vec![g(CS, CS, u, u)]),
            ("COMPUTE/uav > COMPUTE/srv", vec![g(CS, CS, u, s)]),
            ("COMPUTE/uav > COMPUTE/any", vec![g(CS, CS, u, 0)]),
            ("COMPUTE/any > COMPUTE/any", vec![g(CS, CS, 0, 0)]),
            ("COMPUTE/uav > PIXEL/srv", vec![g(CS, PX, u, s)]),
            ("COMPUTE/uav > ALL_SHADING/srv", vec![g(CS, SH, u, s)]),
            ("COMPUTE/uav > COMPUTE+COPY/srv+src", vec![g(CS, CS | CP, u, s | 0x800)]),
            ("COMPUTE/uav > NON_PIXEL/srv", vec![g(CS, NP, u, s)]),
            ("COMPUTE/uav > INDIRECT/arg", vec![g(CS, XI, u, 0x200)]),
            ("COMPUTE/uav > COMPUTE+INDIRECT/srv+arg", vec![g(CS, XI | CS, u, 0x280)]),
            ("ALL_SHADING/uav > ALL_SHADING/srv", vec![g(SH, SH, u, s)]),
            ("COMPUTE/srv > COMPUTE/uav", vec![g(CS, CS, s, u)]),
            ("COMPUTE/srv > COMPUTE/srv", vec![g(CS, CS, s, s)]),
            ("ALL_SHADING/srv > ALL_SHADING/srv", vec![g(SH, SH, s, s)]),
            ("PIXEL/srv > COMPUTE/uav", vec![g(PX, CS, s, u)]),
        ];
        let small = [RECT { left: 0, top: 0, right: 256, bottom: 256 }];
        type Work<'x> = (&'x str, Box<dyn Fn(&List) + 'x>, Box<dyn Fn(&List) + 'x>);
        let works: Vec<Work<'_>> = vec![
            ("no work", Box::new(|_: &List| ()), Box::new(|_: &List| ())),
            ("a dispatch of 64 threads", Box::new(|l: &List| l.SetPipelineState(&pcs)), Box::new(|l: &List| l.Dispatch(1, 1, 1))),
            (
                "a dispatch of 512x256 threads",
                Box::new(|l: &List| l.SetPipelineState(&pcs)),
                Box::new(|l: &List| l.Dispatch(64, 32, 1)),
            ),
            (
                "a draw of 256x256 pixels",
                Box::new(|l: &List| {
                    l.SetPipelineState(&pfull);
                    l.OMSetRenderTargets(1, Some(&rv[0]), false, None);
                    l.RSSetScissorRects(&small);
                }),
                Box::new(|l: &List| l.DrawInstanced(3, 1, 0, 0)),
            ),
        ];
        for (work, before, each) in &works {
            println!("== {work}, then a barrier:");
            for (name, g) in &kinds {
                gpu.report(name, m, &mut |l| {
                    start(l);
                    before(l);
                    let l7: ID3D12GraphicsCommandList7 = l.cast().unwrap();
                    for _ in 0..m {
                        each(l);
                        if !g.is_empty() {
                            l7.Barrier(&[globals(g)]);
                        }
                    }
                });
            }
        }
        println!("== a target written (256x256 px), read by a draw into another, and back: each pair");
        let cases: &[(&str, [i32; 3], [i32; 3])] = &[
            // the target's side, the reader's side: sync, access, layout
            ("pixel, SHADER_RESOURCE", [0x40, 8, 2], [0x10, 0x80, 6]),
            ("pixel, GENERIC_READ", [0x40, 8, 2], [0x10, 0x80, 1]),
            ("pixel+copy, GENERIC_READ (larp)", [0x40, 8, 2], [0x210, 0x880, 1]),
            ("all shading, SHADER_RESOURCE", [0x40, 8, 2], [0x1000, 0x80, 6]),
            ("all shading+copy, GENERIC_READ (larp)", [0x40, 8, 2], [0x1200, 0x880, 1]),
            ("ALL, GENERIC_READ", [1, 8, 2], [1, 0x80, 1]),
        ];
        for (name, write, read) in cases {
            for extra in [&[][..], &[full][..]] {
                let name = format!("{name}{}", if extra.is_empty() { "" } else { " + ALL global" });
                gpu.report(&name, m, &mut |l| {
                    start(l);
                    let l7: ID3D12GraphicsCommandList7 = l.cast().unwrap();
                    l.RSSetScissorRects(&small);
                    for _ in 0..m {
                        l.OMSetRenderTargets(1, Some(&rv[0]), false, None);
                        l.SetPipelineState(&pfull);
                        l.DrawInstanced(3, 1, 0, 0);
                        tex(&l7, &rt[0], *write, *read, extra);
                        l.OMSetRenderTargets(1, Some(&rv[1]), false, None);
                        l.SetPipelineState(&pread);
                        l.DrawInstanced(3, 1, 0, 0);
                        tex(&l7, &rt[0], *read, *write, extra);
                    }
                });
            }
        }

        // Lists and calls: the same 6,400 draws with a depth buffer and 1,600 pixels each, in
        // one list, many lists of one call, or many calls.
        println!("== 6,400 draws of 40x40 pixels cut into lists and calls: the whole, in ms");
        const DRAWS: u32 = 6400;
        let tiny = [RECT { left: 0, top: 0, right: 40, bottom: 40 }];
        for (lists, calls, signals) in
            [(1, 1, false), (20, 1, false), (100, 1, false), (200, 1, false), (400, 1, false), (200, 4, true), (200, 12, false), (200, 12, true), (200, 25, true), (200, 50, true), (200, 100, true)]
        {
            let made: Vec<(ID3D12CommandAllocator, List)> = (0..lists)
                .map(|_| {
                    let a: ID3D12CommandAllocator = d.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                    let l: List = d.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None).unwrap();
                    l.Close().unwrap();
                    (a, l)
                })
                .collect();
            let mut times = Vec::new();
            for turn in 0..40 {
                for (i, (a, l)) in made.iter().enumerate() {
                    a.Reset().unwrap();
                    l.Reset(a, None).unwrap();
                    if i == 0 {
                        l.EndQuery(&gpu.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    }
                    start(l);
                    l.OMSetRenderTargets(1, Some(&rv[0]), false, None);
                    l.SetPipelineState(&pfull);
                    l.RSSetScissorRects(&tiny);
                    for _ in 0..DRAWS / lists {
                        l.DrawInstanced(3, 1, 0, 0);
                    }
                    if i + 1 == made.len() {
                        l.EndQuery(&gpu.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                        l.ResolveQueryData(&gpu.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &gpu.back, 0);
                    }
                    l.Close().unwrap();
                }
                let all: Vec<Option<ID3D12CommandList>> = made.iter().map(|(_, l)| l.cast().ok()).collect();
                for part in all.chunks(all.len().div_ceil(calls)) {
                    gpu.queue.ExecuteCommandLists(part);
                    if signals {
                        let v = gpu.at.get() + 1;
                        gpu.at.set(v);
                        gpu.queue.Signal(&gpu.fence, v).unwrap();
                    }
                }
                let v = gpu.at.get() + 1;
                gpu.at.set(v);
                gpu.queue.Signal(&gpu.fence, v).unwrap();
                while gpu.fence.GetCompletedValue() < v {
                    std::hint::spin_loop();
                }
                let mut p = std::ptr::null_mut();
                gpu.back.Map(0, None, Some(&mut p)).unwrap();
                let t = std::slice::from_raw_parts(p.cast::<u64>(), 2);
                if turn > 8 {
                    times.push((t[1] - t[0]) as f64 / gpu.freq * 1e3);
                }
                gpu.back.Unmap(0, None);
            }
            times.sort_by(f64::total_cmp);
            println!("{lists} lists, {calls} calls{}: {:.3} ms ({:.3}-{:.3})", if signals { ", a signal each" } else { "" }, times[times.len() / 2], times[2], times[times.len() - 3]);
        }
    }
}
