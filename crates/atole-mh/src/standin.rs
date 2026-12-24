//! Lightweight zero-driver-call COM `ID3D12PipelineState` stand-in wrapper.
//!
//! Replaces per-PSO D3D12 stand-in PSO creation (which cost ~80-200 us per PSO
//! in `CreatePipelineState`) while presenting a distinct, ref-counted COM
//! pointer for `pso_map()` lookups, `QueryInterface`, `AddRef`/`Release`,
//! `SetName`, `GetDevice`, and lazy `GetCachedBlob`.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, Ordering};

use mh_d3d12_raw::guids::{
    guid_eq, IID_ID3D12_DEVICE_CHILD, IID_ID3D12_OBJECT, IID_ID3D12_PAGEABLE,
    IID_ID3D12_PIPELINE_STATE, IID_IUNKNOWN,
};
use mh_d3d12_raw::types::{
    D3D12ShaderBytecode, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE, D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, E_FAIL,
    E_NOINTERFACE,
};
use mh_d3d12_raw::vtables::{
    ID3D12Device, ID3D12Device2, ID3D12DeviceChildVtbl, ID3D12ObjectVtbl, ID3D12PageableVtbl,
    ID3D12PipelineState, ID3D12PipelineStateVtbl, ID3D12RootSignature, ID3DBlob, IUnknown,
    IUnknownVtbl,
};
use mh_d3d12_raw::{ComPtr, GUID, HRESULT};
use mh_dxil::dxbc::null_vs_bytecode;

use crate::cache::get_pso_cache_state;
use crate::engine::{unregister_emu_pso, FnCreateGfxPso};
use crate::stream::AlignedStreamBuf;

const S_OK: HRESULT = 0;
const E_POINTER: HRESULT = 0x8000_4003u32 as HRESULT;
const DXGI_ERROR_NOT_FOUND: HRESULT = 0x887A_0002u32 as HRESULT;

/// Returns `true` if `riid` is an interface implemented by [`EmuStandInPso`].
#[inline]
pub fn is_supported_pso_riid(riid: &GUID) -> bool {
    guid_eq(riid, &IID_IUNKNOWN)
        || guid_eq(riid, &IID_ID3D12_OBJECT)
        || guid_eq(riid, &IID_ID3D12_DEVICE_CHILD)
        || guid_eq(riid, &IID_ID3D12_PAGEABLE)
        || guid_eq(riid, &IID_ID3D12_PIPELINE_STATE)
}

#[repr(C)]
pub struct EmuStandInPso {
    pub vtbl: *const ID3D12PipelineStateVtbl,
    ref_count: AtomicU32,
    device: *mut ID3D12Device,
    gfx_rs: *mut ID3D12RootSignature,
    create_gfx_pso: Option<FnCreateGfxPso>,
    is_line: bool,
}

// SAFETY: `ref_count` is atomic; `device` and `gfx_rs` are immutable COM pointers
// retained for the lifetime of the stand-in PSO (or null in unit tests).
unsafe impl Send for EmuStandInPso {}
// SAFETY: Same invariants as `Send`.
unsafe impl Sync for EmuStandInPso {}

static STANDIN_VTBL: ID3D12PipelineStateVtbl = ID3D12PipelineStateVtbl {
    base: ID3D12PageableVtbl {
        base: ID3D12DeviceChildVtbl {
            base: ID3D12ObjectVtbl {
                base: IUnknownVtbl {
                    query_interface: si_query_interface,
                    add_ref: si_add_ref,
                    release: si_release,
                },
                get_private_data: si_get_private_data,
                set_private_data: si_set_private_data,
                set_private_data_interface: si_set_private_data_interface,
                set_name: si_set_name,
            },
            get_device: si_get_device,
        },
    },
    get_cached_blob: si_get_cached_blob,
};

impl EmuStandInPso {
    /// Allocates a new ref-counted stand-in PSO (`ref_count = 1`).
    ///
    /// # Safety
    /// If non-null, `device` and `gfx_rs` must be live COM pointers. This
    /// function calls `AddRef` on non-null `device` and `gfx_rs` and releases
    /// them on final `Release`.
    pub unsafe fn new_raw(
        device: *mut ID3D12Device,
        gfx_rs: *mut ID3D12RootSignature,
        create_gfx_pso: Option<FnCreateGfxPso>,
        is_line: bool,
    ) -> *mut c_void {
        if !device.is_null() {
            // SAFETY: Caller guarantees `device` is live.
            unsafe {
                ((*(*device).vtbl).base.base.add_ref)(device as *mut _);
            }
        }
        if !gfx_rs.is_null() {
            // SAFETY: Caller guarantees `gfx_rs` is live.
            unsafe {
                ((*(*gfx_rs).vtbl).base.base.base.add_ref)(gfx_rs as *mut _);
            }
        }
        let boxed = Box::new(Self {
            vtbl: &STANDIN_VTBL,
            ref_count: AtomicU32::new(1),
            device,
            gfx_rs,
            create_gfx_pso,
            is_line,
        });
        Box::into_raw(boxed) as *mut c_void
    }
}

impl Drop for EmuStandInPso {
    fn drop(&mut self) {
        if !self.gfx_rs.is_null() {
            // SAFETY: We took one ref in `new_raw`.
            unsafe {
                ((*(*self.gfx_rs).vtbl).base.base.base.release)(self.gfx_rs as *mut _);
            }
            self.gfx_rs = ptr::null_mut();
        }
        if !self.device.is_null() {
            // SAFETY: We took one ref in `new_raw`.
            unsafe {
                ((*(*self.device).vtbl).base.base.release)(self.device as *mut _);
            }
            self.device = ptr::null_mut();
        }
    }
}

unsafe extern "system" fn si_query_interface(
    this: *mut IUnknown,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: Checked `ppv` non-null above.
    unsafe {
        *ppv = ptr::null_mut();
    }
    if this.is_null() || riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: Caller guarantees `riid` is readable.
    if is_supported_pso_riid(unsafe { &*riid }) {
        // SAFETY: `this` is a live `EmuStandInPso`.
        let p = this as *mut EmuStandInPso;
        unsafe {
            (*p).ref_count.fetch_add(1, Ordering::Relaxed);
            *ppv = this as *mut c_void;
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn si_add_ref(this: *mut IUnknown) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` is a live `EmuStandInPso`.
    unsafe { (*(this as *mut EmuStandInPso)).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn si_release(this: *mut IUnknown) -> u32 {
    if this.is_null() {
        return 0;
    }
    let p = this as *mut EmuStandInPso;
    // SAFETY: `this` is a live `EmuStandInPso` owned by caller ref.
    let prev = unsafe { (*p).ref_count.fetch_sub(1, Ordering::AcqRel) };
    if prev == 1 {
        fence(Ordering::Acquire);
        unregister_emu_pso(p as usize);
        // SAFETY: Last reference dropped; allocated via `Box::into_raw`.
        unsafe {
            drop(Box::from_raw(p));
        }
        0
    } else {
        prev.saturating_sub(1)
    }
}

unsafe extern "system" fn si_get_private_data(
    _this: *mut c_void,
    _guid: *const GUID,
    p_data_size: *mut u32,
    _p_data: *mut c_void,
) -> HRESULT {
    if !p_data_size.is_null() {
        // SAFETY: Caller supplied writable `p_data_size`.
        unsafe {
            *p_data_size = 0;
        }
    }
    DXGI_ERROR_NOT_FOUND
}

unsafe extern "system" fn si_set_private_data(
    _this: *mut c_void,
    _guid: *const GUID,
    _data_size: u32,
    _p_data: *const c_void,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn si_set_private_data_interface(
    _this: *mut c_void,
    _guid: *const GUID,
    _p_data: *const IUnknown,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn si_set_name(_this: *mut c_void, _name: *const u16) -> HRESULT {
    S_OK
}

unsafe extern "system" fn si_get_device(
    this: *mut c_void,
    riid: *const GUID,
    ppv_device: *mut *mut c_void,
) -> HRESULT {
    if ppv_device.is_null() {
        return E_POINTER;
    }
    // SAFETY: Checked `ppv_device` non-null.
    unsafe {
        *ppv_device = ptr::null_mut();
    }
    if this.is_null() || riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: `this` is a live `EmuStandInPso`.
    let dev = unsafe { (*(this as *mut EmuStandInPso)).device };
    if dev.is_null() {
        return E_FAIL;
    }
    // SAFETY: `dev` is retained by `EmuStandInPso`.
    unsafe { ((*(*dev).vtbl).base.base.query_interface)(dev as *mut _, riid, ppv_device) }
}

unsafe extern "system" fn si_get_cached_blob(
    this: *mut ID3D12PipelineState,
    pp_blob: *mut *mut ID3DBlob,
) -> HRESULT {
    if pp_blob.is_null() {
        return E_POINTER;
    }
    // SAFETY: Checked `pp_blob` non-null.
    unsafe {
        *pp_blob = ptr::null_mut();
    }
    if this.is_null() {
        return E_FAIL;
    }
    // SAFETY: `this` is a live `EmuStandInPso`.
    let si = unsafe { &*(this as *mut EmuStandInPso) };
    if si.device.is_null() || si.gfx_rs.is_null() {
        return E_FAIL;
    }
    let Some(create_gfx) = si.create_gfx_pso else {
        return E_FAIL;
    };
    let Some(pst_cell) = get_pso_cache_state(si.device as usize) else {
        return E_FAIL;
    };
    let Ok(mut pst) = pst_cell.lock() else {
        return E_FAIL;
    };
    if pst.global_standin_pso.is_none() {
        let null_vs = null_vs_bytecode();
        if null_vs.is_empty() {
            return E_FAIL;
        }
        let mut buf = AlignedStreamBuf::new();
        buf.append_subobj(
            mh_d3d12_raw::types::D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            si.gfx_rs,
        );
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
            D3D12ShaderBytecode {
                p_shader_bytecode: null_vs.as_ptr() as *const c_void,
                bytecode_length: null_vs.len(),
            },
        );
        buf.append_subobj(
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
            if si.is_line {
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE
            } else {
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
            },
        );
        let desc = buf.as_mut_stream_desc();
        let mut raw_pso: *mut c_void = ptr::null_mut();
        // SAFETY: `si.device` implements `ID3D12Device2` when created via `hk_dev_create_pipeline_state`.
        let hr = unsafe {
            create_gfx(
                si.device as *mut ID3D12Device2,
                &desc,
                &IID_ID3D12_PIPELINE_STATE,
                &mut raw_pso,
            )
        };
        if hr < 0 || raw_pso.is_null() {
            return hr;
        }
        // SAFETY: `create_gfx` succeeded with `IID_ID3D12_PIPELINE_STATE`.
        pst.global_standin_pso = unsafe { ComPtr::from_raw(raw_pso as *mut ID3D12PipelineState) };
    }
    let Some(ref pso) = pst.global_standin_pso else {
        return E_FAIL;
    };
    // SAFETY: `pso` is held alive by `pst` lock.
    unsafe { ((*(*pso.as_ptr()).vtbl).get_cached_blob)(pso.as_ptr(), pp_blob) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::is_emu_pso;

    #[test]
    fn standin_com_lifecycle_and_qi() {
        // SAFETY: Passing null device/rs is supported for isolated COM lifecycle tests.
        let raw = unsafe { EmuStandInPso::new_raw(ptr::null_mut(), ptr::null_mut(), None, false) };
        assert!(!raw.is_null());
        let unk = raw as *mut IUnknown;
        // SAFETY: `unk` is a live `EmuStandInPso` with ref_count == 1.
        unsafe {
            assert_eq!(((*(*unk).vtbl).add_ref)(unk), 2);
            let mut out: *mut c_void = ptr::null_mut();
            assert_eq!(
                ((*(*unk).vtbl).query_interface)(unk, &IID_ID3D12_PIPELINE_STATE, &mut out),
                S_OK
            );
            assert_eq!(out, raw);
            let mut bad: *mut c_void = raw;
            let fake_iid = GUID::from_u128(0x1234_5678_1234_5678_1234_5678_1234_5678);
            assert_eq!(
                ((*(*unk).vtbl).query_interface)(unk, &fake_iid, &mut bad),
                E_NOINTERFACE
            );
            assert!(bad.is_null());
            let pso = raw as *mut ID3D12PipelineState;
            assert_eq!(
                ((*(*pso).vtbl).base.base.base.set_name)(raw, [b't' as u16, 0].as_ptr()),
                S_OK
            );
            assert_eq!(((*(*unk).vtbl).release)(unk), 2);
            assert_eq!(((*(*unk).vtbl).release)(unk), 1);
            assert_eq!(((*(*unk).vtbl).release)(unk), 0);
        }
        assert!(!is_emu_pso(raw));
    }
}
