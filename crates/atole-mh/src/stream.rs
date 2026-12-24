//! Read-only parser and 8-byte-aligned builder for `D3D12_PIPELINE_STATE_STREAM_DESC`.
//!
//! Mirrors `refs/mesh-hybrid-cpp/src/proxy/stream.{h,cpp}`.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;

use mh_d3d12_raw::types::{
    D3D12PipelineStateStreamDesc, D3D12PipelineStateSubobjectType, D3D12ShaderBytecode,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
};
use mh_d3d12_raw::vtables::ID3D12RootSignature;

const MAX_SUBOBJECTS: usize = 256;

/// Returns the 8-byte-aligned total subobject size in a D3D12 pipeline state stream
/// (Win64 MSVC ABI, matching `CD3DX12_PIPELINE_STATE_STREAM_*`).
pub const fn subobj_size(t: D3D12PipelineStateSubobjectType) -> usize {
    match t {
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE => 16,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS
        | D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS => 24,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT => 40,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND => 336,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER => 48,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL => 56,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT => 24,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS => 40,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC => 16,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO => 24,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS => 8,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1 => 64,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING => 32,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2 => 64,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1 => 48,
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2 => 48,
        _ => 0,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SubObj<T: Copy> {
    typ: D3D12PipelineStateSubobjectType,
    inner: T,
}

#[derive(Clone, Copy, Debug)]
pub struct StreamItem {
    pub typ: D3D12PipelineStateSubobjectType,
    pub ptr: *const u8,
    pub size: usize,
}

/// Read-only parsed view of a `D3D12_PIPELINE_STATE_STREAM_DESC`.
#[derive(Clone, Debug)]
pub struct StreamView {
    pub total: usize,
    pub ok: bool,
    pub items: Vec<StreamItem>,
}

impl StreamView {
    /// Parses a raw `D3D12_PIPELINE_STATE_STREAM_DESC` pointer.
    ///
    /// # Safety
    /// If non-null, `desc` and its `p_pipeline_state_subobject_stream[..size_in_bytes]`
    /// must remain valid and readable while the returned `StreamView` is used.
    pub unsafe fn parse(desc: *const D3D12PipelineStateStreamDesc) -> Self {
        if desc.is_null() {
            return Self {
                total: 0,
                ok: false,
                items: Vec::new(),
            };
        }
        // SAFETY: Caller guarantees `desc` is readable.
        let d = unsafe { &*desc };
        if d.p_pipeline_state_subobject_stream.is_null() || d.size_in_bytes == 0 {
            return Self {
                total: 0,
                ok: false,
                items: Vec::new(),
            };
        }
        // SAFETY: Caller guarantees stream buffer is readable for `d.size_in_bytes`.
        let base = d.p_pipeline_state_subobject_stream as *const u8;
        let total = d.size_in_bytes;
        let mut off = 0usize;
        let mut items = Vec::new();
        while total >= 4 && off <= total - 4 {
            let mut t: D3D12PipelineStateSubobjectType = 0;
            // SAFETY: `off <= total - 4`, so 4 bytes at `base + off` are in bounds.
            unsafe {
                ptr::copy_nonoverlapping(base.add(off), &mut t as *mut u32 as *mut u8, 4);
            }
            let sz = subobj_size(t);
            if sz == 0 || sz > total - off || items.len() >= MAX_SUBOBJECTS {
                return Self {
                    total,
                    ok: false,
                    items: Vec::new(),
                };
            }
            // SAFETY: `off + sz <= total`.
            items.push(StreamItem {
                typ: t,
                ptr: unsafe { base.add(off) },
                size: sz,
            });
            off += sz;
        }
        if off != total {
            return Self {
                total,
                ok: false,
                items: Vec::new(),
            };
        }
        Self {
            total,
            ok: true,
            items,
        }
    }

    pub fn find(&self, typ: D3D12PipelineStateSubobjectType) -> Option<&StreamItem> {
        self.items.iter().find(|it| it.typ == typ)
    }

    /// Reads a `D3D12_SHADER_BYTECODE` subobject if present and non-empty.
    ///
    /// # Safety
    /// The underlying stream buffer must still be live and readable.
    pub unsafe fn shader(&self, typ: D3D12PipelineStateSubobjectType) -> Option<D3D12ShaderBytecode> {
        let it = self.find(typ)?;
        if it.size < 24 {
            return None;
        }
        // SAFETY: `it.ptr` points to a valid 24-byte `SubObj<D3D12ShaderBytecode>` (`offsetof(inner) == 8`).
        let bc = unsafe {
            let mut val = core::mem::MaybeUninit::<D3D12ShaderBytecode>::uninit();
            ptr::copy_nonoverlapping(
                it.ptr.add(8),
                val.as_mut_ptr() as *mut u8,
                size_of::<D3D12ShaderBytecode>(),
            );
            val.assume_init()
        };
        if bc.p_shader_bytecode.is_null() || bc.bytecode_length == 0 {
            return None;
        }
        Some(bc)
    }

    /// Reads the `ID3D12RootSignature*` subobject if present.
    ///
    /// # Safety
    /// The underlying stream buffer must still be live and readable.
    pub unsafe fn root_signature(&self) -> *mut ID3D12RootSignature {
        let Some(it) = self.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE) else {
            return ptr::null_mut();
        };
        if it.size < 16 {
            return ptr::null_mut();
        }
        // SAFETY: `it.ptr` points to a valid 16-byte `SubObj<*mut ID3D12RootSignature>` (`offsetof(inner) == 8`).
        unsafe {
            let mut rs: *mut ID3D12RootSignature = ptr::null_mut();
            ptr::copy_nonoverlapping(
                it.ptr.add(8),
                &mut rs as *mut _ as *mut u8,
                size_of::<*mut ID3D12RootSignature>(),
            );
            rs
        }
    }

    /// Returns the ordered list of subobject type ids present in the stream.
    pub fn subobject_types(&self) -> Vec<u32> {
        self.items.iter().map(|it| it.typ).collect()
    }

    /// Human-readable comma-separated list of subobject names for diagnostics.
    pub fn describe_subobjects(&self) -> String {
        let mut out = String::new();
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(subobject_type_name(it.typ));
        }
        out
    }

    /// `true` if an `INPUT_LAYOUT` subobject is present (even if empty).
    pub fn has_input_layout(&self) -> bool {
        self.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT).is_some()
    }

    /// Reads `(p_input_element_descs, num_elements)` from the `INPUT_LAYOUT`
    /// subobject when present.
    ///
    /// # Safety
    /// The underlying stream buffer must still be live and readable.
    pub unsafe fn input_layout_info(&self) -> Option<(u64, u32)> {
        let it = self.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT)?;
        if it.size < 24 {
            return None;
        }
        // SAFETY: `SubObj<D3D12_INPUT_LAYOUT_DESC>` has `ptr` at +8 and `num_elements` at +16.
        unsafe {
            let mut p: *const c_void = ptr::null();
            ptr::copy_nonoverlapping(
                it.ptr.add(8),
                &mut p as *mut _ as *mut u8,
                size_of::<*const c_void>(),
            );
            let mut n = 0u32;
            ptr::copy_nonoverlapping(it.ptr.add(16), &mut n as *mut _ as *mut u8, 4);
            Some((p as u64, n))
        }
    }

    /// Reads the `FLAGS` subobject value (`D3D12_PIPELINE_STATE_FLAGS`) if present.
    pub fn read_flags(&self) -> Option<u32> {
        let it = self.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS)?;
        if it.size < 8 {
            return None;
        }
        // SAFETY: `SubObj<D3D12_PIPELINE_STATE_FLAGS>` has the u32 inner at +4.
        let mut v = 0u32;
        unsafe {
            ptr::copy_nonoverlapping(it.ptr.add(4), &mut v as *mut _ as *mut u8, 4);
        }
        Some(v)
    }
}

/// Human-readable name for a `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE` value.
pub fn subobject_type_name(t: D3D12PipelineStateSubobjectType) -> &'static str {
    match t {
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE => "ROOT_SIGNATURE",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS => "VS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS => "PS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS => "DS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS => "HS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS => "GS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS => "CS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT => "STREAM_OUTPUT",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND => "BLEND",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK => "SAMPLE_MASK",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER => "RASTERIZER",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL => "DEPTH_STENCIL",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT => "INPUT_LAYOUT",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE => "IB_STRIP_CUT_VALUE",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY => "PRIMITIVE_TOPOLOGY",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS => "RT_FORMATS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT => "DEPTH_STENCIL_FORMAT",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC => "SAMPLE_DESC",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK => "NODE_MASK",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO => "CACHED_PSO",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS => "FLAGS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1 => "DEPTH_STENCIL1",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING => "VIEW_INSTANCING",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS => "AS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS => "MS",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2 => "DEPTH_STENCIL2",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1 => "RASTERIZER1",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2 => "RASTERIZER2",
        _ => "UNKNOWN",
    }
}

/// `D3D12_PIPELINE_STATE_FLAG_TOOL_DEBUG` (0x1).
pub const D3D12_PIPELINE_STATE_FLAG_TOOL_DEBUG: u32 = 0x1;
/// `D3D12_PIPELINE_STATE_FLAG_ALLOW_DERIVATION` (0x2).
pub const D3D12_PIPELINE_STATE_FLAG_ALLOW_DERIVATION: u32 = 0x2;

/// Sanitizes a `FLAGS` subobject value for a converted graphics PSO: keeps only
/// documented `D3D12_PIPELINE_STATE_FLAGS` bits and clears unknown garbage that
/// would make `CreatePipelineState` fail with `E_INVALIDARG`.
pub fn sanitize_gfx_pipeline_flags(flags: u32) -> u32 {
    flags & (D3D12_PIPELINE_STATE_FLAG_TOOL_DEBUG | D3D12_PIPELINE_STATE_FLAG_ALLOW_DERIVATION)
}

/// Lightweight diagnostic snapshot of a raw pipeline-state stream buffer.
#[derive(Clone, Debug, Default)]
pub struct StreamDiag {
    pub ok: bool,
    pub types: Vec<u32>,
    pub description: String,
    pub flags: Option<u32>,
    pub has_input_layout: bool,
    pub input_layout_elements: Option<u32>,
}

/// Parses a raw (8-byte aligned) pipeline-state stream byte slice for logging.
/// Never returns dangling pointers: all data is copied into owned values.
pub fn inspect_stream_bytes(bytes: &[u8]) -> StreamDiag {
    if bytes.is_empty() || !bytes.len().is_multiple_of(8) {
        return StreamDiag::default();
    }
    let desc = D3D12PipelineStateStreamDesc {
        size_in_bytes: bytes.len(),
        p_pipeline_state_subobject_stream: bytes.as_ptr() as *mut c_void,
    };
    // SAFETY: `desc` references `bytes`, which is readable for `bytes.len()` during this call.
    let sv = unsafe { StreamView::parse(&desc) };
    if !sv.ok {
        return StreamDiag::default();
    }
    let mut d = StreamDiag {
        ok: true,
        types: sv.subobject_types(),
        description: sv.describe_subobjects(),
        flags: sv.read_flags(),
        has_input_layout: sv.has_input_layout(),
        input_layout_elements: None,
    };
    // SAFETY: `bytes` is still alive inside this function.
    if let Some((_, n)) = unsafe { sv.input_layout_info() } {
        d.input_layout_elements = Some(n);
    }
    d
}

/// Guaranteed 8-byte-aligned backing buffer for `D3D12_PIPELINE_STATE_STREAM_DESC`.
#[derive(Clone, Debug, Default)]
pub struct AlignedStreamBuf {
    words: Vec<u64>,
}

impl AlignedStreamBuf {
    pub fn new() -> Self {
        Self { words: Vec::new() }
    }

    pub fn append_raw(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let n_words = bytes.len().div_ceil(8);
        let start = self.words.len();
        self.words.resize(start + n_words, 0);
        // SAFETY: `self.words[start..]` has `n_words * 8 >= bytes.len()` writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.words[start..].as_mut_ptr() as *mut u8,
                bytes.len(),
            );
        }
    }

    pub fn append_subobj<T: Copy>(&mut self, typ: D3D12PipelineStateSubobjectType, value: T) {
        debug_assert!(core::mem::align_of::<T>() <= 8);
        let obj = SubObj { typ, inner: value };
        let byte_len = size_of::<SubObj<T>>();
        let n_words = byte_len.div_ceil(8);
        let start = self.words.len();
        self.words.resize(start + n_words, 0);
        // SAFETY: `self.words[start..]` has `n_words * 8 >= byte_len` writable bytes.
        unsafe {
            ptr::copy_nonoverlapping(
                &obj as *const SubObj<T> as *const u8,
                self.words[start..].as_mut_ptr() as *mut u8,
                byte_len,
            );
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `u64` words are initialized and aligned.
        unsafe { core::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.words.len() * 8) }
    }

    pub fn len_bytes(&self) -> usize {
        self.words.len() * 8
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn as_mut_stream_desc(&mut self) -> D3D12PipelineStateStreamDesc {
        D3D12PipelineStateStreamDesc {
            size_in_bytes: self.words.len() * 8,
            p_pipeline_state_subobject_stream: if self.words.is_empty() {
                ptr::null_mut()
            } else {
                self.words.as_mut_ptr() as *mut c_void
            },
        }
    }

    /// Appends an empty `D3D12_INPUT_LAYOUT_DESC` subobject
    /// (`p_input_element_descs = null`, `num_elements = 0`, 24 bytes total).
    ///
    /// Converted graphics PSOs (vertex+pixel) created from a mesh pipeline state
    /// stream must not inherit a non-empty input layout: the converted pipeline
    /// pulls everything from the emulated vertices. The root signature must be
    /// created with `ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT` for this subobject to
    /// be accepted by the driver.
    pub fn append_empty_input_layout(&mut self) {
        // SubObj<D3D12_INPUT_LAYOUT_DESC>: u32 type (0..4), pad (4..8),
        // p_input_element_descs = null (8..16), num_elements = 0 (16..20),
        // tail padding (20..24).
        let mut raw = [0u8; 24];
        raw[0..4].copy_from_slice(&D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT.to_le_bytes());
        self.append_raw(&raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mh_d3d12_raw::types::D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS;

    #[test]
    fn parses_ms_and_as_subobjects_from_aligned_stream() {
        let fake_ms = [0x11u8; 32];
        let fake_as = [0x22u8; 16];
        let mut buf = AlignedStreamBuf::new();
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            0xDEAD_BEEFusize as *mut ID3D12RootSignature,
        );
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
            D3D12ShaderBytecode {
                p_shader_bytecode: fake_ms.as_ptr() as *const c_void,
                bytecode_length: fake_ms.len(),
            },
        );
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS,
            D3D12ShaderBytecode {
                p_shader_bytecode: fake_as.as_ptr() as *const c_void,
                bytecode_length: fake_as.len(),
            },
        );
        let desc = buf.as_mut_stream_desc();
        // SAFETY: `buf`, `fake_ms`, and `fake_as` remain alive for the entire check.
        unsafe {
            let sv = StreamView::parse(&desc);
            assert!(sv.ok);
            assert_eq!(sv.items.len(), 3);
            assert_eq!(sv.root_signature() as usize, 0xDEAD_BEEF);
            let ms = sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS).unwrap();
            assert_eq!(ms.bytecode_length, 32);
            let as_bc = sv.shader(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS).unwrap();
            assert_eq!(as_bc.bytecode_length, 16);
            assert!(sv.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS).is_none());
        }
    }

    #[test]
    fn empty_input_layout_and_diagnostics_helpers() {
        let mut buf = AlignedStreamBuf::new();
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            ptr::null_mut::<ID3D12RootSignature>(),
        );
        buf.append_empty_input_layout();
        buf.append_subobj(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, 0x2u32);
        let desc = buf.as_mut_stream_desc();
        // SAFETY: `buf` is alive for the duration of the check.
        let sv = unsafe { StreamView::parse(&desc) };
        assert!(sv.ok);
        assert!(sv.has_input_layout());
        // SAFETY: `buf` is alive.
        let (p, n) = unsafe { sv.input_layout_info() }.expect("input layout info");
        assert_eq!(p, 0);
        assert_eq!(n, 0);
        assert_eq!(sv.read_flags(), Some(0x2));
        let types = sv.subobject_types();
        assert_eq!(
            types,
            vec![
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT,
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS,
            ]
        );
        let desc_str = sv.describe_subobjects();
        assert_eq!(desc_str, "ROOT_SIGNATURE,INPUT_LAYOUT,FLAGS");

        let diag = inspect_stream_bytes(buf.as_bytes());
        assert!(diag.ok);
        assert_eq!(diag.flags, Some(0x2));
        assert!(diag.has_input_layout);
        assert_eq!(diag.input_layout_elements, Some(0));
        assert!(diag.description.contains("INPUT_LAYOUT"));
    }

    #[test]
    fn rejects_invalid_or_truncated_stream() {
        let bad = [0xFFu8; 16];
        let desc = D3D12PipelineStateStreamDesc {
            size_in_bytes: bad.len(),
            p_pipeline_state_subobject_stream: bad.as_ptr() as *mut c_void,
        };
        // SAFETY: `bad` is valid for 16 bytes.
        let sv = unsafe { StreamView::parse(&desc) };
        assert!(!sv.ok);
        assert!(sv.items.is_empty());

        // SAFETY: null pointer is explicitly handled.
        let sv_null = unsafe { StreamView::parse(ptr::null()) };
        assert!(!sv_null.ok);
    }

    #[test]
    fn subobj_sizes_match_win64_sdk_and_688_byte_mesh_stream() {
        assert_eq!(subobj_size(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_STREAM_OUTPUT), 40);
        assert_eq!(subobj_size(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING), 32);
        assert_eq!(subobj_size(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2), 64);
        assert_eq!(subobj_size(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2), 48);

        // Synthetic 688-byte stream mirroring D3DX12_MESH_SHADER_PIPELINE_STATE_DESC (with DS1).
        let layout: &[(D3D12PipelineStateSubobjectType, usize)] = &[
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, 16),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS, 24),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, 24),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, 24),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, 336),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, 8),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, 48),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, 64),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, 8),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, 40),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, 8),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, 16),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK, 8),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO, 24),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, 8),
            (D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING, 32),
        ];
        let mut raw = Vec::new();
        for &(typ, sz) in layout {
            assert_eq!(subobj_size(typ), sz);
            raw.extend_from_slice(&typ.to_le_bytes());
            raw.resize(raw.len() + (sz - 4), 0);
        }
        assert_eq!(raw.len(), 688);
        let desc = D3D12PipelineStateStreamDesc {
            size_in_bytes: raw.len(),
            p_pipeline_state_subobject_stream: raw.as_mut_ptr() as *mut c_void,
        };
        // SAFETY: `raw` is valid for 688 bytes.
        let sv = unsafe { StreamView::parse(&desc) };
        assert!(sv.ok);
        assert_eq!(sv.items.len(), layout.len());
        assert!(sv.find(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS).is_some());
    }
}
