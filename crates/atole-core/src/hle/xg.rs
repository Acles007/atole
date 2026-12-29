//! `xg_xs.dll`: the console's texture layout library (ported from
//! `refs/vodka/crates/larp-hle/src/modules/xg.rs` and
//! `refs/vodka/crates/larp-formats/src/texture.rs`).
#![allow(non_snake_case)]
// Title code passes pointers the real library would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicU32, Ordering};

use super::xg_texture::{Dimension, Error, Layout, Swizzle, Texture, TextureDesc};
use super::{HleExport, HleModule};
use crate::logging;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, S_OK};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

/// `D3D12_RESOURCE_DESC`, whose layout field carries `0x100 | swizzle
/// mode` on the console (1 row major, 0 "pick one").
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ResourceDesc {
    pub dimension: u32,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub format: u32,
    pub samples: u32,
    pub quality: u32,
    pub layout: u32,
    pub flags: u32,
}
const _: () = assert!(size_of::<ResourceDesc>() == 0x38);

const SWIZZLED: u32 = 0x100;
const ROW_MAJOR: u32 = 1;
const ALLOW_RENDER_TARGET: u32 = 1;
const ALLOW_DEPTH_STENCIL: u32 = 2;
const TEXTURE_1D: u32 = 2;
const TEXTURE_3D: u32 = 4;

/// The mode the console's library picks for a description: linear for 1D,
/// the XOR render and depth modes for targets, else 4 KiB standard
/// (`.ttpf` textures without a mode of their own use it).
///
/// shortcut: the rule of the library's older optimal-mode function (any
/// size, 2D, 3D and cubes alike); `XGSuggestSwizzleMode` itself is newer
/// than every copy we could check. Revisit if streamed textures come out
/// scrambled.
fn suggested(desc: &ResourceDesc) -> Swizzle {
    if desc.dimension == TEXTURE_1D {
        Swizzle::LINEAR
    } else if desc.flags & ALLOW_DEPTH_STENCIL != 0 {
        Swizzle::SW_64KB_Z_X
    } else if desc.flags & ALLOW_RENDER_TARGET != 0 {
        Swizzle::SW_64KB_R_X
    } else {
        Swizzle::SW_4KB_S
    }
}

/// `(desc, flags, out layout)`; the title passes flags 0 and puts the
/// result in the description's layout field.
pub extern "system" fn XGSuggestSwizzleMode(
    desc: *const ResourceDesc,
    _flags: u32,
    out: *mut u32,
) -> HRESULT {
    // SAFETY: the title passes a description and room for the layout
    // (either may be null).
    match unsafe { (desc.as_ref(), out.as_mut()) } {
        (Some(desc), Some(out)) => {
            *out = SWIZZLED | suggested(desc).0;
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

#[repr(C)]
pub struct Computer {
    vtable: &'static Vtable,
    refs: AtomicU32,
    desc: ResourceDesc,
    mips: u32,
    texture: Texture,
}

type This = *mut Computer;

fn computer<'a>(this: This) -> &'a Computer {
    // SAFETY: called from computer methods only.
    unsafe { &*this }
}

pub extern "system" fn XGCreateTextureComputer(
    desc: *const ResourceDesc,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description and room for a pointer.
    let (Some(&desc), false) = (unsafe { desc.as_ref() }, out.is_null()) else {
        return E_INVALIDARG;
    };
    let Some(texture) = texture(&desc) else {
        logging::warn(format_args!(
            "stage=xg_texture_computer_no_layout desc={desc:?}"
        ));
        return E_INVALIDARG;
    };
    logging::debug(format_args!(
        "stage=xg_texture_computer_made width={} height={} format={} layout=0x{:x} size={}",
        desc.width, desc.height, desc.format, desc.layout, texture.size
    ));
    let mips = texture.planes[0].layout.mips.len() as u32;
    let computer = Box::new(Computer {
        vtable: &VTABLE,
        refs: AtomicU32::new(1),
        desc,
        mips,
        texture,
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(computer)) };
    S_OK
}

fn texture(desc: &ResourceDesc) -> Option<Texture> {
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    let swizzle = match desc.layout {
        0 => suggested(desc),
        ROW_MAJOR => Swizzle::LINEAR,
        l if l & !0xff == SWIZZLED => Swizzle(l & 0xff),
        _ => return None,
    };
    let texture = Texture::new(&TextureDesc {
        dimension,
        width: u32::try_from(desc.width).ok()?,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array),
        mips: u32::from(desc.mips),
        format: desc.format,
        samples: desc.samples.max(1),
        swizzle,
    })
    .ok()?;
    // The layout struct has room for 15 mips.
    (texture.planes[0].layout.mips.len() <= MIPS).then_some(texture)
}

const MIPS: usize = 15;

/// Mip levels of a resource description: the full chain for 0, as
/// `GetResourceAllocationInfo` reads it.
fn full_mip_count(desc: &ResourceDesc) -> u32 {
    let depth = if desc.dimension == TEXTURE_3D {
        u64::from(desc.depth_or_array)
    } else {
        1
    };
    match desc.mips {
        0 => {
            64 - desc
                .width
                .max(u64::from(desc.height))
                .max(depth)
                .max(1)
                .leading_zeros()
        }
        n => u32::from(n),
    }
}

/// The console layout of a texture description, for allocation sizing
/// (`refs/vodka` `larp-gpu/src/resource.rs` `layout_key`).
fn allocation_layout(desc: &ResourceDesc) -> Option<Texture> {
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    let swizzle = match desc.layout {
        0 => suggested(desc),
        ROW_MAJOR => Swizzle::LINEAR,
        l if l & !0xff == SWIZZLED => Swizzle(l & 0xff),
        _ => return None,
    };
    let mips = full_mip_count(desc);
    if !(1..=16).contains(&mips) {
        return None;
    }
    let texture = Texture::new(&TextureDesc {
        dimension,
        width: u32::try_from(desc.width).ok()?,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array),
        mips,
        format: desc.format,
        samples: desc.samples.max(1),
        swizzle,
    })
    .ok()?;
    (texture.planes[0].layout.mips.len() <= MIPS).then_some(texture)
}

/// Bytes per element and block edge of a console format, for descriptions
/// with no console layout (`refs/vodka` `larp-gpu/src/resource.rs`
/// `element`).
fn element(format: u32) -> Option<(u64, u64)> {
    Some(match format {
        1..=4 => (16, 1),
        5..=8 => (12, 1),
        9..=22 => (8, 1),
        23..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1),
        118..=120 => (3, 1),
        48..=59 | 68 | 69 | 85 | 86 | 115 => (2, 1),
        60..=65 | 190 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return None,
    })
}

/// Console allocation `(size, alignment)` for a resource description, as the
/// console runtime's `GetResourceAllocationInfo` reports it: textures take
/// their console layout's own size and alignment (4 KiB for the 4 KiB
/// modes, where a PC runtime says 64 KiB), other descriptions the packed
/// mip/slice/sample chain rounded up to 64 KiB. The title keeps these sizes
/// in its texture tables and its streaming asserts when they disagree with
/// the streamed layout (`refs/vodka` `larp-gpu/src/resource.rs` `footprint`).
pub(crate) fn allocation_footprint(desc: &ResourceDesc) -> Option<(u64, u64)> {
    const BUFFER: u32 = 1;
    const MIB_4: u64 = 4 << 20;
    if desc.dimension != BUFFER {
        if let Some(texture) = allocation_layout(desc) {
            let alignment = desc.alignment.max(texture.alignment);
            if alignment == 0 || !alignment.is_power_of_two() {
                return None;
            }
            return Some((
                texture.size.checked_next_multiple_of(alignment)?,
                alignment,
            ));
        }
    }
    let bytes = if desc.dimension == BUFFER {
        desc.width
    } else {
        let (element_size, block) = element(desc.format)?;
        let (depth, slices) = if desc.dimension == TEXTURE_3D {
            (u64::from(desc.depth_or_array), 1u64)
        } else {
            (1u64, u64::from(desc.depth_or_array))
        };
        let height = u64::from(desc.height);
        let mips = full_mip_count(desc);
        let mut chain = 0u64;
        for mip in 0..mips.min(64) {
            let w = (desc.width >> mip).max(1).div_ceil(block);
            let h = (height >> mip).max(1).div_ceil(block);
            let d = (depth >> mip).max(1);
            chain = chain.checked_add(
                w.checked_mul(h)?
                    .checked_mul(d)?
                    .checked_mul(element_size)?,
            )?;
        }
        chain
            .checked_mul(slices)?
            .checked_mul(u64::from(desc.samples.max(1)))?
    };
    if bytes == 0 {
        return None;
    }
    let minimum = if desc.samples > 1 { MIB_4 } else { KIB_64 };
    let alignment = desc.alignment.max(minimum);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some((bytes.checked_next_multiple_of(KIB_64)?, alignment))
}

/// One resource's placement in a multi-resource console allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedAllocation {
    pub(crate) offset: u64,
    pub(crate) alignment: u64,
    pub(crate) size: u64,
}

/// Console allocation of one or more resources laid out one after another
/// (`refs/vodka` `larp-gpu/src/resource.rs` `place`), used by
/// `GetResourceAllocationInfo` / `GetResourceAllocationInfo2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllocationPlacement {
    pub(crate) size: u64,
    pub(crate) alignment: u64,
    pub(crate) each: Vec<PlacedAllocation>,
}

const KIB_64: u64 = 64 << 10;

/// Places console resource descriptions one after another. `None` when any
/// description has no known console footprint (the caller reports `u64::MAX`).
pub(crate) fn place_allocations(descs: &[ResourceDesc]) -> Option<AllocationPlacement> {
    let mut size = 0u64;
    let mut alignment = KIB_64;
    let mut each = Vec::with_capacity(descs.len());
    for desc in descs {
        let (one_size, one_alignment) = allocation_footprint(desc)?;
        if one_alignment == 0 || !one_alignment.is_power_of_two() {
            return None;
        }
        let offset = size.next_multiple_of(one_alignment);
        each.push(PlacedAllocation {
            offset,
            alignment: one_alignment,
            size: one_size,
        });
        size = offset.checked_add(one_size)?;
        alignment = alignment.max(one_alignment);
    }
    Some(AllocationPlacement {
        size,
        alignment,
        each,
    })
}

/// Console resource description from a raw `D3D12_RESOURCE_DESC` as passed
/// by the title to the console device methods.
pub(crate) fn resource_desc_from_raw(
    d: &mh_d3d12_raw::types::D3D12ResourceDesc,
) -> ResourceDesc {
    ResourceDesc {
        dimension: d.dimension,
        alignment: d.alignment,
        width: d.width,
        height: d.height,
        depth_or_array: d.depth_or_array_size,
        mips: d.mip_levels,
        format: d.format,
        samples: d.sample_desc.count,
        quality: d.sample_desc.quality,
        layout: d.layout,
        flags: d.flags,
    }
}

/// Console resource description from the leading description of a raw
/// `D3D12_RESOURCE_DESC1` (`GetResourceAllocationInfo2`).
pub(crate) fn resource_desc_from_raw1(
    d: &mh_d3d12_raw::types::D3D12ResourceDesc1,
) -> ResourceDesc {
    ResourceDesc {
        dimension: d.dimension,
        alignment: d.alignment,
        width: d.width,
        height: d.height,
        depth_or_array: d.depth_or_array_size,
        mips: d.mip_levels,
        format: d.format,
        samples: d.sample_desc.count,
        quality: d.sample_desc.quality,
        layout: d.layout,
        flags: d.flags,
    }
}

/// PC DXGI format for a console format word: console depth/stencil encodings
/// 118..120 map to PC 45..47 (the reverse of the console's PC-facing forms).
pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// DXGI format family (typeless head of the format's cast family), mirroring
/// VODKA `resource::family`: a view of a typed resource in another family is
/// an invalid call on the PC host and removes the device.
pub(crate) fn format_family(format: u32) -> u32 {
    const FAMILIES: [(u32, u32); 22] = [
        (1, 4),
        (5, 8),
        (9, 14),
        (15, 18),
        (19, 22),
        (23, 25),
        (27, 32),
        (33, 38),
        (39, 43),
        (44, 47),
        (48, 52),
        (53, 59),
        (60, 65),
        (70, 72),
        (73, 75),
        (76, 78),
        (79, 81),
        (82, 84),
        (90, 91),
        (92, 93),
        (94, 96),
        (97, 99),
    ];
    match format {
        87 => 90,
        88 => 92,
        f => FAMILIES
            .iter()
            .find(|&&(first, last)| (first..=last).contains(&f))
            .map_or(f, |&(first, _)| first),
    }
}

/// Typed depth/stencil formats and their typeless family head, mirroring
/// VODKA `resource::DEPTH_FORMATS`. PC only allows shader views of typeless
/// depth resources, so host copies are made typeless.
pub(crate) const DEPTH_TYPELESS: [(u32, u32); 4] = [
    (20, 19),
    (40, 39),
    (45, 44),
    (55, 53),
];

/// The typeless family head of a typed depth/stencil format, if it is one.
pub(crate) fn depth_typeless(format: u32) -> Option<u32> {
    DEPTH_TYPELESS
        .iter()
        .find(|&&(typed, _)| typed == format)
        .map(|&(_, typeless)| typeless)
}

/// sRGB formats and their linear twins, mirroring VODKA `resource::SRGB`. PC
/// has no sRGB unordered access views.
pub(crate) const SRGB_FORMATS: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// The linear twin of an sRGB format, if it is one.
pub(crate) fn srgb_linear(format: u32) -> Option<u32> {
    SRGB_FORMATS
        .iter()
        .find(|&&(srgb, _)| srgb == format)
        .map(|&(_, linear)| linear)
}

/// Typeless DXGI formats (no element interpretation for a shader view). A
/// format is the typeless head of its family and shares the family with the
/// next format number (e.g. 82 BC5_TYPELESS but not 83 BC5_UNORM).
pub(crate) fn is_typeless_format(format: u32) -> bool {
    format_family(format) == format && format_family(format.saturating_add(1)) == format
}

/// Parsed description and tiling of a placed texture view backed by title
/// memory (`resource_words` is the console's 14-word resource description).
#[derive(Debug, Clone)]
#[allow(dead_code)] // width/height/depth fields kept for diagnostics and tests
pub(crate) struct PlacedTextureShape {
    /// PC `D3D12_RESOURCE_DESC` used to create the host texture.
    pub(crate) pc_desc: mh_d3d12_raw::types::D3D12ResourceDesc,
    pub(crate) dimension: Dimension,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth_or_array: u32,
    pub(crate) mips: u32,
    /// Array slices (1 for 3D textures, which carry depth inside a mip).
    pub(crate) slices: u32,
    pub(crate) element_bytes: u32,
    /// Bytes of the tiled plane (also the title-memory copy length).
    pub(crate) plane_bytes: u64,
    pub(crate) layout: Layout,
}

fn resource_desc_from_words(words: &[u32; 14]) -> ResourceDesc {
    ResourceDesc {
        dimension: words[0],
        alignment: u64::from(words[2]) | u64::from(words[3]) << 32,
        width: u64::from(words[4]) | u64::from(words[5]) << 32,
        height: words[6],
        depth_or_array: (words[7] & 0xffff) as u16,
        mips: (words[7] >> 16) as u16,
        format: words[8],
        samples: words[9],
        quality: words[10],
        layout: words[11],
        flags: words[12],
    }
}

/// Parses a placed texture resource description into a host-creatable shape.
/// Returns `None` for anything out of scope or unsupported (buffers/1D,
/// invalid extents, mips/samples/quality, stencil/typeless/unknown formats,
/// unknown swizzle layouts and non-addressable XOR modes).
pub(crate) fn placed_texture_shape(words: &[u32; 14]) -> Option<PlacedTextureShape> {
    let desc = resource_desc_from_words(words);
    const TEXTURE_2D: u32 = 3;
    const TEXTURE_3D: u32 = 4;
    let dimension = match desc.dimension {
        TEXTURE_2D => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    let width = u32::try_from(desc.width).ok()?;
    let height = desc.height;
    if width == 0 || width > 16384 || height == 0 || height > 16384 {
        return None;
    }
    let depth_or_array = u32::from(desc.depth_or_array);
    if depth_or_array == 0 || depth_or_array > 2048 {
        return None;
    }
    if desc.mips > 15 || desc.samples != 1 || desc.quality != 0 {
        return None;
    }
    let fmt = super::xg_texture::format(desc.format)?;
    if fmt.stencil || is_typeless_format(desc.format) {
        return None;
    }
    let depth3d = if dimension == Dimension::Tex3d {
        depth_or_array
    } else {
        1
    };
    let full_mips = 32 - width.max(height).max(depth3d).max(1).leading_zeros();
    if u32::from(desc.mips) > full_mips {
        return None;
    }
    let texture = texture(&desc)?;
    if texture.planes.len() != 1 {
        return None;
    }
    let layout = &texture.planes[0].layout;
    if !layout.addressable() || layout.mips.is_empty() || layout.mips.len() > MIPS {
        return None;
    }
    let mips = u32::try_from(layout.mips.len()).ok()?;
    let slices = if dimension == Dimension::Tex3d {
        1
    } else {
        depth_or_array
    };
    let plane_bytes = layout.size;
    if plane_bytes == 0 {
        return None;
    }
    let element_bytes = layout.desc.element_bytes;
    let pc_desc = mh_d3d12_raw::types::D3D12ResourceDesc {
        dimension: desc.dimension,
        alignment: 0,
        width: u64::from(width),
        height,
        depth_or_array_size: desc.depth_or_array,
        mip_levels: u16::try_from(mips).ok()?,
        format: pc_format(desc.format),
        sample_desc: mh_d3d12_raw::types::DxgiSampleDesc {
            count: 1,
            quality: 0,
        },
        layout: 0,
        flags: 0,
    };
    Some(PlacedTextureShape {
        pc_desc,
        dimension,
        width,
        height,
        depth_or_array,
        mips,
        slices,
        element_bytes,
        plane_bytes,
        layout: layout.clone(),
    })
}

/// Whether an SRV description (`view_desc_words` already in PC layout with
/// `pc_format` applied to word 0) is valid for the host texture of `shape`.
/// Rejects buffers, MSAA, cube and mismatched dimensions or ranges.
pub(crate) fn placed_texture_view_fits(
    shape: &PlacedTextureShape,
    view_dimension: u32,
    view_desc_words: &[u32; 10],
) -> bool {
    if view_desc_words[0] != shape.pc_desc.format {
        return false;
    }
    let first_mip = view_desc_words[4];
    let mip_levels = view_desc_words[5];
    if first_mip >= shape.mips {
        return false;
    }
    if mip_levels != 0 && mip_levels > shape.mips - first_mip {
        return false;
    }
    match view_dimension {
        // D3D12_SRV_DIMENSION_TEXTURE2D: a plain 2D view requires a single
        // slice resource (array resources need TEXTURE2D_ARRAY on PC). Word 6
        // is PlaneSlice and must be zero: the host texture has one plane.
        4 => shape.dimension == Dimension::Tex2d && shape.slices == 1 && view_desc_words[6] == 0,
        // D3D12_SRV_DIMENSION_TEXTURE2D_ARRAY; word 8 is PlaneSlice.
        5 => {
            if shape.dimension != Dimension::Tex2d || view_desc_words[8] != 0 {
                return false;
            }
            let first_slice = view_desc_words[6];
            let array_size = view_desc_words[7];
            if first_slice >= shape.slices {
                return false;
            }
            array_size == 0 || array_size <= shape.slices - first_slice
        }
        // D3D12_SRV_DIMENSION_TEXTURE3D
        8 => shape.dimension == Dimension::Tex3d,
        // Buffer, 1D, MSAA, cube, ray tracing and unknown dimensions.
        _ => false,
    }
}

/// Detiles one subresource (`slice * mips + mip`) of a placed texture into a
/// 256-byte row-pitch linear buffer suitable for `WriteToSubresource`.
/// Returns `(row_pitch, depth_pitch)`.
pub(crate) fn detile_placed_texture_subresource(
    shape: &PlacedTextureShape,
    tiled: &[u8],
    subresource: u32,
    linear: &mut Vec<u8>,
) -> Result<(u32, u32), Error> {
    let layout = &shape.layout;
    if !layout.addressable() {
        return Err(Error::Unsupported);
    }
    if shape.mips == 0 || subresource >= shape.mips.saturating_mul(shape.slices) {
        return Err(Error::Invalid);
    }
    let mip = subresource % shape.mips;
    let slice = subresource / shape.mips;
    let m = layout.mips.get(mip as usize).ok_or(Error::Invalid)?;
    let element_bytes = shape.element_bytes as usize;
    let row_bytes = (m.width as usize)
        .checked_mul(element_bytes)
        .ok_or(Error::TooSmall)?;
    if row_bytes == 0 {
        return Err(Error::TooSmall);
    }
    let row_pitch = row_bytes
        .checked_add(255)
        .ok_or(Error::TooSmall)?
        & !255usize;
    let depth_pitch = row_pitch
        .checked_mul(m.height as usize)
        .ok_or(Error::TooSmall)?;
    let linear_len = depth_pitch
        .checked_mul(m.depth as usize)
        .ok_or(Error::TooSmall)?;
    if row_pitch > u32::MAX as usize || depth_pitch > u32::MAX as usize {
        return Err(Error::TooSmall);
    }
    let plane_len = usize::try_from(shape.plane_bytes).map_err(|_| Error::TooSmall)?;
    if tiled.len() < plane_len {
        return Err(Error::TooSmall);
    }
    linear.clear();
    linear.resize(linear_len, 0);
    layout.detile(tiled, mip, slice, linear, row_pitch, depth_pitch)?;
    Ok((row_pitch as u32, depth_pitch as u32))
}

/// One mip in the layout the title reads (offsets 0x00, 0x08, 0x10 and
/// 0x1c are read by the title; the rest follow the library's
/// older public shape).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MipOut {
    pub size: u64,
    pub offset: u64,
    pub slice_size: u64,
    pub pitch_texels: u32,
    pub pitch_bytes: u32,
    pub alignment: u32,
    /// Width, height in elements, depth or array size.
    pub padded: [u32; 3],
    pub elements: [u32; 2],
    pub texels: [u32; 2],
    pub depth_or_array: u32,
    pub samples: u32,
    pub swizzle: u32,
    pub bank_rotation: [u64; 2],
    pub slice_depth: u32,
    pub in_tail: u32,
    /// Where a tail mip starts in elements: x bits 0-10, y 11-21.
    pub tail_position: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PlaneOut {
    /// 1 data, 7 depth, 8 stencil (metadata planes are not made).
    pub usage: u32,
    pub size: u64,
    pub slice_size: u64,
    pub offset: u64,
    pub alignment: u64,
    pub element_bytes: u32,
    pub standard_mips: u32,
    pub tail_mips: u32,
    pub mips: [MipOut; MIPS],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LayoutOut {
    pub size: u64,
    pub alignment: u64,
    pub mips: u32,
    pub planes: u32,
    pub plane: [PlaneOut; 4],
    pub dimension: u32,
}
const _: () = assert!(size_of::<MipOut>() == 0x70);
const _: () = assert!(size_of::<PlaneOut>() == 0x6c8);
const _: () = assert!(size_of::<LayoutOut>() == 0x1b40);

/// The mode a tail mip is reported in: the 256-byte one of its kind (3 for
/// the render kind, which GFX10 lacks), the depth mode itself.
fn tail_swizzle(swizzle: Swizzle) -> u32 {
    match swizzle.0 {
        2 | 6 | 10 | 18 | 22 | 26 => Swizzle::SW_256B_D.0,
        23 | 27 => 3,
        24 => swizzle.0,
        _ => Swizzle::SW_256B_S.0,
    }
}

fn mip_out(desc: &ResourceDesc, l: &Layout, i: usize) -> MipOut {
    let m = &l.mips[i];
    let bpe = u64::from(l.desc.element_bytes);
    let block = l.desc.block;
    let three_d = desc.dimension == TEXTURE_3D;
    let array = u32::from(desc.depth_or_array).max(1);
    let mut out = MipOut {
        pitch_texels: m.pitch * block,
        pitch_bytes: m.pitch * l.desc.element_bytes,
        padded: [m.pitch, m.rows, if three_d { m.depth_pitch } else { array }],
        elements: [m.width, m.height],
        texels: [((desc.width >> i) as u32).max(1), (desc.height >> i).max(1)],
        depth_or_array: if three_d { m.depth } else { array },
        samples: l.desc.samples,
        slice_depth: l.block[2],
        ..MipOut::default()
    };
    let slice = u64::from(m.pitch) * u64::from(m.rows) * bpe;
    let depth = u64::from(if three_d { m.depth_pitch } else { 1 });
    match m.tail {
        None => {
            out.offset = m.offset;
            out.slice_size = slice * u64::from(l.desc.samples);
            out.size = out.slice_size * depth;
            out.alignment = l.alignment as u32;
            out.swizzle = l.desc.swizzle.0;
        }
        Some(t) => {
            out.in_tail = 1;
            out.alignment = 256;
            out.swizzle = tail_swizzle(l.desc.swizzle);
            if l.thick {
                // A 3D tail mip is placed by position, not by offset.
                out.slice_size = l.alignment / u64::from(l.block[2]);
                out.tail_position = t.x | t.y << 11;
            } else {
                out.offset = u64::from(t.offset);
                out.slice_size = slice;
            }
            out.size = out.slice_size * depth;
        }
    }
    out
}

extern "system" fn add_ref(this: This) -> u32 {
    computer(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release(this: This) -> u32 {
    let refs = &computer(this).refs;
    let old = {
        let mut cur = refs.load(Ordering::Acquire);
        loop {
            if cur == 0 {
                // Stray/duplicate release: fail closed, never free twice.
                return 0;
            }
            match refs.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break cur,
                Err(observed) => cur = observed,
            }
        }
    };
    if old == 1 {
        // SAFETY: made by `Box::into_raw` in `XGCreateTextureComputer`; the
        // last reference is gone.
        drop(unsafe { Box::from_raw(this) });
        0
    } else {
        old - 1
    }
}

extern "system" fn layout(this: This, out: *mut LayoutOut) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let c = computer(this);
    // SAFETY: the title passes room for the layout structure; `write_bytes`
    // count is in units of `LayoutOut`, so one zeroes the whole structure
    // (every field and padding byte) before use.
    let out = unsafe {
        out.write_bytes(0, 1);
        &mut *out
    };
    out.size = c.texture.size;
    out.alignment = c.texture.alignment;
    out.mips = c.mips;
    out.planes = c.texture.planes.len() as u32;
    out.dimension = c.desc.dimension;
    // The library calls a depth plane "depth" only beside stencil or
    // without mips.
    let depth =
        c.desc.flags & ALLOW_DEPTH_STENCIL != 0 && (c.texture.planes.len() > 1 || c.mips == 1);
    for (plane, p) in out.plane.iter_mut().zip(&c.texture.planes) {
        let l = &p.layout;
        plane.usage = match (p.stencil, depth) {
            (true, _) => 8,
            (false, true) => 7,
            (false, false) => 1,
        };
        plane.size = l.size;
        plane.slice_size = l.slice_size;
        plane.offset = p.offset;
        plane.alignment = l.alignment;
        plane.element_bytes = l.desc.element_bytes;
        plane.standard_mips = l.first_tail_mip;
        plane.tail_mips = c.mips - l.first_tail_mip;
        for (i, mip) in plane.mips.iter_mut().take(l.mips.len()).enumerate() {
            *mip = mip_out(&c.desc, l, i);
        }
    }
    S_OK
}

/// The plane, its mip and array slice for a subresource index, and the
/// tiled bytes and the linear bytes the copy touches.
struct CopyArgs<'a> {
    layout: &'a Layout,
    mip: u32,
    slice: u32,
    tiled: usize,
    linear: usize,
}

fn copy_args(
    c: &Computer,
    plane: u32,
    subresource: u32,
    row: u32,
    depth: u32,
) -> Option<CopyArgs<'_>> {
    let p = c.texture.planes.get(plane as usize)?;
    let l = &p.layout;
    let (mip, slice) = (subresource % c.mips, subresource / c.mips);
    let m = l.mips.get(mip as usize)?;
    let bytes = m.width as usize * l.desc.element_bytes as usize;
    let depths = l.subresource_depth(mip) as usize;
    let linear = (depths - 1) * depth as usize + (m.height as usize - 1) * row as usize + bytes;
    Some(CopyArgs {
        layout: l,
        mip,
        slice,
        tiled: (p.offset + l.size) as usize,
        linear,
    })
}

fn result(r: Result<(), Error>) -> HRESULT {
    match r {
        Ok(()) => S_OK,
        Err(Error::Unsupported) => E_NOTIMPL,
        Err(_) => E_INVALIDARG,
    }
}

/// `(tiled base, plane, subresource, linear, row pitch, depth pitch)`.
extern "system" fn copy_into(
    this: This,
    tiled: *mut u8,
    plane: u32,
    subresource: u32,
    linear: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    let c = computer(this);
    let Some(a) = copy_args(c, plane, subresource, row, depth) else {
        return E_INVALIDARG;
    };
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    let offset = c.texture.planes[plane as usize].offset as usize;
    // SAFETY: the title's memory holds the whole texture and its rows.
    let (tiled, linear) = unsafe {
        (
            std::slice::from_raw_parts_mut(tiled.add(offset), a.tiled - offset),
            std::slice::from_raw_parts(linear, a.linear),
        )
    };
    let r = a
        .layout
        .tile(tiled, a.mip, a.slice, linear, row as usize, depth as usize);
    if r.is_err() {
        logging::warn(format_args!(
            "stage=xg_copy_into_failed result={r:?} subresource={subresource}"
        ));
    }
    result(r)
}

/// `(linear, plane, subresource, sample, tiled base, row pitch, depth
/// pitch)`.
#[allow(clippy::too_many_arguments)]
extern "system" fn copy_from(
    this: This,
    linear: *mut u8,
    plane: u32,
    subresource: u32,
    _sample: u32,
    tiled: *const u8,
    row: u32,
    depth: u32,
) -> HRESULT {
    let c = computer(this);
    let Some(a) = copy_args(c, plane, subresource, row, depth) else {
        return E_INVALIDARG;
    };
    if tiled.is_null() || linear.is_null() {
        return E_INVALIDARG;
    }
    let offset = c.texture.planes[plane as usize].offset as usize;
    // SAFETY: the title's memory holds the whole texture and its rows.
    let (tiled, linear) = unsafe {
        (
            std::slice::from_raw_parts(tiled.add(offset), a.tiled - offset),
            std::slice::from_raw_parts_mut(linear, a.linear),
        )
    };
    let r = a
        .layout
        .detile(tiled, a.mip, a.slice, linear, row as usize, depth as usize);
    if r.is_err() {
        logging::warn(format_args!(
            "stage=xg_copy_from_failed result={r:?} subresource={subresource}"
        ));
    }
    result(r)
}

#[repr(C)]
pub struct PackedMips {
    pub standard: u8,
    pub packed: u8,
    pub tiles: u32,
    pub start: u32,
}

#[repr(C)]
pub struct SubresourceTiling {
    pub width: u32,
    pub height: u16,
    pub depth: u16,
    pub start: u32,
}

const TILE: u64 = 64 << 10;

/// `(total tiles, packed mips, tile shape in texels, in: room / out:
/// count, first, subresource tilings)`, in 64 KiB tiles of plane 0, for 2D
/// 64 KiB modes only (others fail, as on the console). The mip tail is the
/// packed part, tile 0 of each slice; tilings list the standard mips of
/// every slice in turn. With a tail the console's library lists two slices
/// at most and zeroes all but the first; so do we (the title reads slice 0
/// only).
extern "system" fn tiling(
    this: This,
    tiles: *mut u32,
    packed: *mut PackedMips,
    shape: *mut [u32; 3],
    count: *mut u32,
    first: u32,
    out: *mut SubresourceTiling,
) -> HRESULT {
    let c = computer(this);
    let l = &c.texture.planes[0].layout;
    if l.alignment != TILE {
        return E_FAIL;
    }
    if l.thick {
        return E_NOTIMPL;
    }
    let standard = l.first_tail_mip;
    let tail = standard < c.mips;
    let tail_tiles = match standard {
        0 => l.slice_size / TILE,
        s if s < c.mips => l.mips[s as usize - 1].offset / TILE,
        _ => 0,
    };
    let block = l.desc.block;
    // SAFETY: each output is null or room for its value; `out` has room
    // for `*count` entries.
    unsafe {
        if let Some(t) = tiles.as_mut() {
            *t = (l.size / TILE) as u32;
        }
        if let Some(p) = packed.as_mut() {
            *p = PackedMips {
                standard: standard as u8,
                packed: (c.mips - standard) as u8,
                tiles: tail_tiles as u32,
                start: 0,
            };
        }
        if let Some(s) = shape.as_mut() {
            *s = [l.block[0] * block, l.block[1] * block, l.block[2]];
        }
        if let Some(n) = count.as_mut() {
            let slices = if tail { l.slices.min(2) } else { l.slices };
            let wanted = (standard * slices).saturating_sub(first).min(*n);
            if wanted > 0 && out.is_null() {
                *n = 0;
                return E_INVALIDARG;
            }
            for i in 0..wanted {
                let (slice, mip) = ((first + i) / standard, (first + i) % standard);
                let m = &l.mips[mip as usize];
                let entry = if tail && slice > 0 {
                    SubresourceTiling {
                        width: 0,
                        height: 0,
                        depth: 0,
                        start: 0,
                    }
                } else {
                    SubresourceTiling {
                        width: m.pitch / l.block[0],
                        height: (m.rows / l.block[1]) as u16,
                        depth: 1,
                        start: ((u64::from(slice) * l.slice_size + m.offset) / TILE) as u32,
                    }
                };
                out.add(i as usize).write(entry);
            }
            *n = wanted;
        }
    }
    S_OK
}

/// Slot 0x30 `(plane, mip, x, y, z or slice, sample, bit position)`: an
/// element's byte offset from the texture's start. The title reads
/// texels of a 128x4 `4KB_S` texture on the CPU through it (title+0x5151c90);
/// an error returned as an offset made it read wild memory. 0 if outside.
extern "system" fn element_offset(
    this: This,
    plane: u32,
    mip: u32,
    x: u64,
    y: u32,
    z: u32,
    _sample: u32,
    bit: *mut u32,
) -> u64 {
    if !bit.is_null() {
        // SAFETY: the caller passes room for the bit position or null.
        unsafe { bit.write(0) };
    }
    let Some(p) = computer(this).texture.planes.get(plane as usize) else {
        return 0;
    };
    let x = u32::try_from(x).unwrap_or(u32::MAX);
    match p.layout.offset(mip, x, y, z) {
        Ok(at) => p.offset + at,
        Err(e) => {
            logging::warn(format_args!(
                "stage=xg_element_outside mip={mip} x={x} y={y} z={z} error={e:?}"
            ));
            0
        }
    }
}

/// Slots the title does not call: size, alignment, offsets, coordinates,
/// view descriptor, tiled-resource query.
extern "system" fn unused(this: This) -> HRESULT {
    logging::warn(format_args!(
        "stage=xg_method_unimplemented desc={:?}",
        computer(this).desc
    ));
    E_NOTIMPL
}

#[repr(C)]
struct Vtable([*const (); 13]);
// SAFETY: function addresses only.
unsafe impl Sync for Vtable {}

static VTABLE: Vtable = Vtable([
    add_ref as *const (),   // 0x00
    release as *const (),   // 0x08
    layout as *const (),    // 0x10
    unused as *const (),    // 0x18 size
    unused as *const (),    // 0x20 alignment
    unused as *const (),    // 0x28 mip offset
    element_offset as *const (), // 0x30
    unused as *const (),    // 0x38 element coordinate
    copy_into as *const (), // 0x40
    copy_from as *const (), // 0x48
    tiling as *const (),    // 0x50
    unused as *const (),    // 0x58 view descriptor
    unused as *const (),    // 0x60 tiled resource?
]);

macro_rules! export {
    ($f:ident) => {
        HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

pub(super) fn module() -> HleModule {
    HleModule {
        name: "xg",
        dlls: &["xg_xs.dll"],
        exports: vec![
            export!(XGCreateTextureComputer),
            export!(XGSuggestSwizzleMode),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_copies_keep_both_slabs_and_tail_mips_distinct() {
        // The GFX10 cloud fixture from #991, through the entry points used
        // by the title. Write every mip before reading back any of them.
        let desc = ResourceDesc {
            dimension: TEXTURE_3D,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array: 32,
            mips: 0,
            format: 28,
            samples: 1,
            quality: 0,
            layout: SWIZZLED | Swizzle::SW_64KB_S.0,
            flags: 0,
        };
        let mut this = std::ptr::null_mut();
        assert_eq!(XGCreateTextureComputer(&desc, &mut this), S_OK);
        let mut out = std::mem::MaybeUninit::<LayoutOut>::uninit();
        assert_eq!(layout(this, out.as_mut_ptr()), S_OK);
        // SAFETY: layout initialized every field on success.
        let info = unsafe { out.assume_init() };
        assert_eq!((info.mips, info.planes, info.size), (7, 1, 0xc0000));
        assert_eq!(info.plane[0].standard_mips, 2);
        assert_eq!(info.plane[0].slice_size, 0x60000);
        let mut tiled = vec![0; info.size as usize];
        let mut inputs = Vec::new();
        for i in 0..info.mips {
            let row = 4 * (64 >> i);
            let pitch = row * (64 >> i);
            let depth = (32u32 >> i).max(1);
            assert_eq!(info.plane[0].mips[i as usize].depth_or_array, depth);
            let data: Vec<u8> = (0..pitch * depth)
                .map(|n| (n / pitch + i * 32 + n % 251) as u8)
                .collect();
            assert_eq!(copy_into(this, tiled.as_mut_ptr(), 0, i, data.as_ptr(), row, pitch), S_OK);
            inputs.push((i, data, row, pitch));
        }
        assert_eq!(element_offset(this, 0, 0, 0, 0, 16, 0, std::ptr::null_mut()), 0x80000);
        for (i, data, row, pitch) in inputs {
            let mut read = vec![0; data.len()];
            assert_eq!(copy_from(this, read.as_mut_ptr(), 0, i, 0, tiled.as_ptr(), row, pitch), S_OK);
            assert!(read == data, "volume mip {i} changed");
        }
        assert_eq!(release(this), 0);
    }

    fn placed_words(
        dimension: u32,
        width: u64,
        height: u32,
        depth_or_array: u16,
        mips: u16,
        format: u32,
        layout: u32,
    ) -> [u32; 14] {
        let mut words = [0u32; 14];
        words[0] = dimension;
        words[2] = 0x1234_5678;
        words[4] = width as u32;
        words[5] = (width >> 32) as u32;
        words[6] = height;
        words[7] = u32::from(depth_or_array) | u32::from(mips) << 16;
        words[8] = format;
        words[9] = 1;
        words[10] = 0;
        words[11] = layout;
        words[12] = 0;
        words
    }

    #[test]
    fn placed_texture_shape_parses_observed_console_descriptions() {
        const SW_4KB_S: u32 = 0x100 | Swizzle::SW_4KB_S.0;
        let mut words = placed_words(3, 256, 128, 1, 0, 61, SW_4KB_S);
        words[1] = 0xdead_beef; // padding ignored
        words[13] = 0xfeed_face; // padding ignored
        let shape = placed_texture_shape(&words).expect("2D R8_UNORM 256x128");
        assert_eq!(shape.pc_desc.dimension, 3);
        assert_eq!(shape.pc_desc.alignment, 0);
        assert_eq!(shape.pc_desc.width, 256);
        assert_eq!(shape.pc_desc.height, 128);
        assert_eq!(shape.pc_desc.depth_or_array_size, 1);
        assert_eq!(shape.pc_desc.mip_levels, 9, "mips=0 resolves the full chain");
        assert_eq!(shape.pc_desc.format, 61);
        assert_eq!(shape.pc_desc.sample_desc.count, 1);
        assert_eq!(shape.pc_desc.sample_desc.quality, 0);
        assert_eq!(shape.pc_desc.layout, 0);
        assert_eq!(shape.pc_desc.flags, 0);
        assert_eq!(shape.dimension, Dimension::Tex2d);
        assert_eq!(shape.element_bytes, 1);
        assert_eq!(shape.mips, 9);
        assert_eq!(shape.slices, 1);
        assert_eq!(shape.plane_bytes, shape.layout.size);
        assert!(shape.plane_bytes > 0);
        assert!(shape.layout.addressable());

        let one = placed_texture_shape(&placed_words(3, 1, 1, 1, 0, 28, SW_4KB_S))
            .expect("2D 1x1 RGBA8");
        assert_eq!(one.mips, 1);
        assert_eq!(one.pc_desc.format, 28);
        assert!(one.plane_bytes > 0);

        let volume = placed_texture_shape(&placed_words(4, 1, 1, 1, 0, 28, SW_4KB_S))
            .expect("3D 1x1x1 RGBA8");
        assert_eq!(volume.dimension, Dimension::Tex3d);
        assert_eq!(volume.pc_desc.dimension, 4);
        assert_eq!(volume.pc_desc.depth_or_array_size, 1);
        assert_eq!(volume.mips, 1);
        assert_eq!(volume.slices, 1);

        let linear = placed_texture_shape(&placed_words(3, 16, 16, 1, 0, 28, 1))
            .expect("linear 2D");
        assert_eq!(linear.pc_desc.layout, 0);
        assert_eq!(linear.mips, 5, "16x16 full chain");
        assert_eq!(linear.plane_bytes, linear.layout.size);
        assert!(linear.layout.addressable());
    }

    #[test]
    fn placed_texture_shape_remaps_console_formats_and_rejects_bad_descs() {
        assert_eq!(pc_format(118), 45);
        assert_eq!(pc_format(119), 46);
        assert_eq!(pc_format(120), 47);
        assert_eq!(pc_format(61), 61);
        const SW_4KB_S: u32 = 0x100 | Swizzle::SW_4KB_S.0;

        // Buffer and 1D are out of scope.
        assert!(placed_texture_shape(&placed_words(1, 64, 1, 1, 1, 28, 1)).is_none());
        assert!(placed_texture_shape(&placed_words(2, 64, 1, 1, 1, 28, 0x100)).is_none());
        // Extents.
        assert!(placed_texture_shape(&placed_words(3, 0, 8, 1, 0, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 8, 0, 1, 0, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 16385, 8, 1, 0, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 8, 16385, 1, 0, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 8, 8, 2049, 0, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 8, 8, 0, 0, 28, SW_4KB_S)).is_none());
        // Mips, samples, quality.
        assert!(placed_texture_shape(&placed_words(3, 8, 8, 1, 16, 28, SW_4KB_S)).is_none());
        assert!(placed_texture_shape(&placed_words(3, 256, 128, 1, 10, 61, SW_4KB_S)).is_none());
        let mut samples = placed_words(3, 8, 8, 1, 0, 28, SW_4KB_S);
        samples[9] = 2;
        assert!(placed_texture_shape(&samples).is_none());
        samples[9] = 0;
        assert!(placed_texture_shape(&samples).is_none());
        let mut quality = placed_words(3, 8, 8, 1, 0, 28, SW_4KB_S);
        quality[10] = 1;
        assert!(placed_texture_shape(&quality).is_none());
        // Unknown, typeless and stencil formats.
        for format in [0, 66, 27, 60, 45, 118] {
            assert!(
                placed_texture_shape(&placed_words(3, 8, 8, 1, 0, format, SW_4KB_S)).is_none(),
                "format {format} must be rejected"
            );
        }
        // Unknown layouts, invalid swizzles and XOR modes.
        for layout in [2, 0x1ff, 0x100 | 17, 0x100 | 23, 0x100 | 24] {
            assert!(
                placed_texture_shape(&placed_words(3, 8, 8, 1, 0, 28, layout)).is_none(),
                "layout 0x{layout:x} must be rejected"
            );
        }
    }

    fn srv_words(
        format: u32,
        dimension: u32,
        first_mip: u32,
        mip_levels: u32,
        first_slice: u32,
        array_size: u32,
    ) -> [u32; 10] {
        [
            format,
            dimension,
            0x1688,
            0,
            first_mip,
            mip_levels,
            first_slice,
            array_size,
            0,
            0,
        ]
    }

    #[test]
    fn placed_texture_view_fits_validates_ranges_and_dimensions() {
        const SW_4KB_S: u32 = 0x100 | Swizzle::SW_4KB_S.0;
        let flat = placed_texture_shape(&placed_words(3, 64, 64, 1, 0, 28, SW_4KB_S))
            .expect("2D 64x64");
        assert_eq!(flat.mips, 7);
        assert!(placed_texture_view_fits(
            &flat,
            4,
            &srv_words(28, 4, 0, 0, 0, 0)
        ));
        assert!(placed_texture_view_fits(
            &flat,
            4,
            &srv_words(28, 4, 2, 5, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &flat,
            4,
            &srv_words(61, 4, 0, 0, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &flat,
            4,
            &srv_words(28, 4, 7, 0, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &flat,
            4,
            &srv_words(28, 4, 2, 6, 0, 0)
        ));
        // Array view of a single-slice 2D texture.
        assert!(placed_texture_view_fits(
            &flat,
            5,
            &srv_words(28, 5, 0, 0, 0, 0)
        ));
        assert!(placed_texture_view_fits(
            &flat,
            5,
            &srv_words(28, 5, 0, 0, 0, 1)
        ));
        assert!(!placed_texture_view_fits(
            &flat,
            5,
            &srv_words(28, 5, 0, 0, 1, 0)
        ));
        assert!(!placed_texture_view_fits(
            &flat,
            5,
            &srv_words(28, 5, 0, 0, 0, 2)
        ));
        let mut plane_slice = srv_words(28, 4, 0, 0, 0, 0);
        plane_slice[6] = 1;
        assert!(!placed_texture_view_fits(&flat, 4, &plane_slice));
        let mut array_plane = srv_words(28, 5, 0, 0, 0, 0);
        array_plane[8] = 1;
        assert!(!placed_texture_view_fits(&flat, 5, &array_plane));

        let array = placed_texture_shape(&placed_words(3, 16, 16, 3, 0, 28, SW_4KB_S))
            .expect("2D array");
        assert_eq!(array.slices, 3);
        assert!(!placed_texture_view_fits(
            &array,
            4,
            &srv_words(28, 4, 0, 0, 0, 0)
        ));
        assert!(placed_texture_view_fits(
            &array,
            5,
            &srv_words(28, 5, 0, 0, 2, 1)
        ));
        assert!(placed_texture_view_fits(
            &array,
            5,
            &srv_words(28, 5, 0, 0, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &array,
            5,
            &srv_words(28, 5, 0, 0, 3, 0)
        ));
        assert!(!placed_texture_view_fits(
            &array,
            5,
            &srv_words(28, 5, 0, 0, 2, 2)
        ));

        let volume = placed_texture_shape(&placed_words(4, 4, 4, 4, 0, 61, SW_4KB_S))
            .expect("3D");
        assert_eq!(volume.mips, 3);
        assert_eq!(volume.slices, 1);
        assert!(placed_texture_view_fits(
            &volume,
            8,
            &srv_words(61, 8, 0, 0, 0, 0)
        ));
        assert!(placed_texture_view_fits(
            &volume,
            8,
            &srv_words(61, 8, 1, 2, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &volume,
            8,
            &srv_words(61, 8, 2, 2, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &volume,
            4,
            &srv_words(61, 4, 0, 0, 0, 0)
        ));
        assert!(!placed_texture_view_fits(
            &volume,
            5,
            &srv_words(61, 5, 0, 0, 0, 0)
        ));
        // Buffer, MSAA, cube and ray tracing dimensions are rejected.
        for dim in [0, 1, 2, 3, 6, 7, 9, 10, 11, 13] {
            assert!(
                !placed_texture_view_fits(&flat, dim, &srv_words(28, dim, 0, 0, 0, 0)),
                "view dimension {dim} must be rejected"
            );
        }
    }

    fn linear_pitch(width: u32, element_bytes: u32) -> (usize, usize) {
        let row_bytes = width as usize * element_bytes as usize;
        let row_pitch = row_bytes.next_multiple_of(256);
        (row_pitch, row_bytes)
    }

    fn detile_roundtrip(shape: &PlacedTextureShape) {
        let layout = &shape.layout;
        let mut tiled = vec![0u8; shape.plane_bytes as usize];
        let mut expected: Vec<Vec<u8>> = Vec::new();
        for slice in 0..shape.slices {
            for mip in 0..shape.mips {
                let sub = slice * shape.mips + mip;
                let m = &layout.mips[mip as usize];
                let (row_pitch, row_bytes) = linear_pitch(m.width, shape.element_bytes);
                let depth_pitch = row_pitch * m.height as usize;
                let mut linear = vec![0u8; depth_pitch * m.depth as usize];
                for z in 0..m.depth as usize {
                    for y in 0..m.height as usize {
                        for x in 0..row_bytes {
                            let value = (0x31 + sub as usize * 17 + z * 29 + y * 13 + x * 7) as u8;
                            linear[z * depth_pitch + y * row_pitch + x] = value;
                        }
                    }
                }
                layout
                    .tile(&mut tiled, mip, slice, &linear, row_pitch, depth_pitch)
                    .expect("tile fixture");
                expected.push(linear);
            }
        }
        let mut linear = Vec::new();
        for (sub, want) in expected.iter().enumerate() {
            let (row_pitch, depth_pitch) =
                detile_placed_texture_subresource(shape, &tiled, sub as u32, &mut linear)
                    .expect("detile subresource");
            let m = &layout.mips[(sub as u32 % shape.mips) as usize];
            let (want_row_pitch, _) = linear_pitch(m.width, shape.element_bytes);
            assert_eq!(row_pitch as usize, want_row_pitch);
            assert_eq!(depth_pitch as usize, want_row_pitch * m.height as usize);
            assert_eq!(&linear, want, "subresource {sub} mismatch");
        }
        let too_far = shape.mips * shape.slices;
        assert_eq!(
            detile_placed_texture_subresource(shape, &tiled, too_far, &mut linear),
            Err(Error::Invalid)
        );
        assert_eq!(
            detile_placed_texture_subresource(shape, &tiled[..1], 0, &mut linear),
            Err(Error::TooSmall)
        );
    }

    #[test]
    fn placed_texture_detile_roundtrips_2d_array_and_3d() {
        const SW_4KB_S: u32 = 0x100 | Swizzle::SW_4KB_S.0;
        let flat = placed_texture_shape(&placed_words(3, 4, 4, 1, 0, 61, SW_4KB_S))
            .expect("2D 4x4");
        detile_roundtrip(&flat);
        let wide = placed_texture_shape(&placed_words(3, 64, 64, 1, 0, 28, SW_4KB_S))
            .expect("2D 64x64");
        detile_roundtrip(&wide);
        let array = placed_texture_shape(&placed_words(3, 8, 8, 2, 0, 28, SW_4KB_S))
            .expect("2D 8x8 array");
        detile_roundtrip(&array);
        let volume = placed_texture_shape(&placed_words(4, 4, 4, 4, 0, 61, SW_4KB_S))
            .expect("3D 4x4x4");
        detile_roundtrip(&volume);
        let linear = placed_texture_shape(&placed_words(3, 4, 4, 1, 0, 28, 1))
            .expect("linear 2D");
        detile_roundtrip(&linear);
        let linear_volume = placed_texture_shape(&placed_words(4, 4, 4, 4, 0, 28, 1))
            .expect("linear 3D");
        detile_roundtrip(&linear_volume);
    }

    #[test]
    fn placed_texture_detile_rejects_xor_swizzle_layout() {
        let xor = Swizzle::SW_4KB_R_X;
        assert!(xor.xor());
        let texture = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 4,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            format: 61,
            samples: 1,
            swizzle: xor,
        })
        .expect("valid XOR layout");
        assert!(!texture.planes[0].layout.addressable());
        let shape = PlacedTextureShape {
            pc_desc: mh_d3d12_raw::types::D3D12ResourceDesc::default(),
            dimension: Dimension::Tex2d,
            width: 4,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            slices: 1,
            element_bytes: 1,
            plane_bytes: texture.planes[0].layout.size,
            layout: texture.planes[0].layout.clone(),
        };
        let tiled = vec![0u8; shape.plane_bytes as usize];
        let mut linear = Vec::new();
        assert_eq!(
            detile_placed_texture_subresource(&shape, &tiled, 0, &mut linear),
            Err(Error::Unsupported)
        );
        assert!(placed_texture_shape(&placed_words(3, 4, 4, 1, 1, 61, 0x100 | xor.0)).is_none());
    }

    #[test]
    fn allocation_footprint_uses_the_console_layout_size_and_alignment() {
        // 4 KiB-mode texture: the console reports its layout size and 4 KiB
        // alignment (a PC runtime would round the allocation up to 64 KiB).
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 128,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            format: 28,
            samples: 1,
            quality: 0,
            layout: SWIZZLED | Swizzle::SW_4KB_S.0,
            flags: 0,
        };
        let (size, alignment) = allocation_footprint(&desc).expect("console layout");
        let texture = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 128,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            format: 28,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        })
        .expect("layout");
        assert_eq!(size, texture.size.next_multiple_of(texture.alignment));
        assert_eq!(alignment, texture.alignment);
        assert!(size >= texture.size);
    }

    #[test]
    fn allocation_footprint_treats_zero_mips_as_the_full_chain() {
        let base = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 0,
            format: 28,
            samples: 1,
            quality: 0,
            layout: SWIZZLED | Swizzle::SW_4KB_S.0,
            flags: 0,
        };
        let explicit = ResourceDesc { mips: 7, ..base };
        assert_eq!(allocation_footprint(&base), allocation_footprint(&explicit));
    }

    #[test]
    fn allocation_footprint_uses_4_kib_layout_size_for_streamed_textures() {
        // A 128x4 streamed texture in a 4 KiB swizzle mode takes 16 KiB with
        // 4 KiB alignment (the title's class table relies on this size).
        let desc = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 128,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            format: 11,
            samples: 1,
            quality: 0,
            layout: SWIZZLED | Swizzle::SW_4KB_S.0,
            flags: 0x30_0000,
        };
        assert_eq!(allocation_footprint(&desc), Some((16 << 10, 4 << 10)));
    }

    #[test]
    fn allocation_footprint_rounds_buffers_to_64_kib() {
        let desc = ResourceDesc {
            dimension: 1,
            alignment: 0,
            width: 1000,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        };
        assert_eq!(
            allocation_footprint(&desc),
            Some((64 << 10, 64 << 10))
        );
    }

    #[test]
    fn place_allocations_offsets_match_console_alignments() {
        // A 16 KiB 4 KiB-aligned streamed texture followed by a buffer: the
        // buffer starts at the next 64 KiB boundary (its own alignment).
        let streamed = ResourceDesc {
            dimension: 3,
            alignment: 0,
            width: 128,
            height: 4,
            depth_or_array: 1,
            mips: 1,
            format: 11,
            samples: 1,
            quality: 0,
            layout: SWIZZLED | Swizzle::SW_4KB_S.0,
            flags: 0,
        };
        let buffer = ResourceDesc {
            dimension: 1,
            alignment: 0,
            width: 1000,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        };
        let placed = place_allocations(&[streamed, buffer]).expect("known sizes");
        assert_eq!(placed.each[0].offset, 0);
        assert_eq!(placed.each[0].size, 16 << 10);
        assert_eq!(placed.each[0].alignment, 4 << 10);
        assert_eq!(placed.each[1].offset, 64 << 10);
        assert_eq!(placed.each[1].size, 64 << 10);
        assert_eq!(placed.size, 128 << 10);
        assert_eq!(placed.alignment, 64 << 10);
    }

    #[test]
    fn place_allocations_reports_unknown_descriptions() {
        let unknown = ResourceDesc {
            dimension: 1,
            alignment: 0,
            width: 0,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 0,
            samples: 1,
            quality: 0,
            layout: 0,
            flags: 0,
        };
        assert!(place_allocations(&[unknown]).is_none());
        assert!(place_allocations(&[]).is_some_and(|p| p.size == 0 && p.alignment == 64 << 10));
    }
}
