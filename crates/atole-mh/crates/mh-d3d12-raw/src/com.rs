//! Safe RAII wrapper [`ComPtr`] for COM interfaces inheriting `IUnknown`.

use core::ffi::c_void;
use core::ptr::{self, NonNull};

use windows_sys::core::{GUID, HRESULT};

use crate::vtables::IUnknownVtbl;

/// Marker trait for `#[repr(C)]` COM interface structs whose first field is a
/// non-null pointer to a vtable starting with the 3 `IUnknownVtbl` slots.
///
/// # Safety
/// Implementors must be `#[repr(C)]` with a leading `*const Vtbl` field where
/// `Vtbl` is `#[repr(C)]` and starts with `IUnknownVtbl` (`QueryInterface`,
/// `AddRef`, `Release`).
pub unsafe trait ComInterface {}

/// Owning smart pointer for a COM interface pointer that calls `Release()` on drop.
#[repr(transparent)]
pub struct ComPtr<T: ComInterface> {
    ptr: NonNull<T>,
}

// SAFETY: COM objects managed by D3D12/DXGI/DXC are internally reference-counted
// with atomic AddRef/Release. Individual method calls must still obey each
// interface's thread-safety contract.
unsafe impl<T: ComInterface> Send for ComPtr<T> {}
// SAFETY: Atomic COM reference counting allows sharing references across threads
// when callers respect per-method thread-safety rules.
unsafe impl<T: ComInterface> Sync for ComPtr<T> {}

impl<T: ComInterface> ComPtr<T> {
    /// Wraps a raw owning COM pointer, returning `None` if null.
    ///
    /// # Safety
    /// If non-null, `ptr` must be a valid owning reference to a live COM object
    /// implementing `T` (so `Drop` may call `Release()` exactly once).
    #[inline]
    pub unsafe fn from_raw(ptr: *mut T) -> Option<Self> {
        NonNull::new(ptr).map(|ptr| Self { ptr })
    }

    /// Returns the borrowed raw COM interface pointer.
    #[inline]
    pub fn as_ptr(&self) -> *mut T {
        self.ptr.as_ptr()
    }

    /// Consumes the wrapper and leaks the owning raw COM pointer to the caller.
    #[inline]
    pub fn into_raw(self) -> *mut T {
        let p = self.ptr.as_ptr();
        core::mem::forget(self);
        p
    }

    /// Calls `IUnknown::QueryInterface` for interface `U` identified by `iid`.
    ///
    /// # Safety
    /// `iid` must be the exact COM IID matching type `U`.
    pub unsafe fn query_interface<U: ComInterface>(&self, iid: &GUID) -> Result<ComPtr<U>, HRESULT> {
        let mut out: *mut c_void = ptr::null_mut();
        // SAFETY: `self.ptr` is a valid live `ComInterface`, so slot 0 of its vtable is `QueryInterface`.
        let hr = unsafe {
            let vtbl = *(self.ptr.as_ptr() as *const *const IUnknownVtbl);
            ((*vtbl).query_interface)(self.ptr.as_ptr() as *mut _, iid, &mut out)
        };
        if hr < 0 {
            return Err(hr);
        }
        // SAFETY: `QueryInterface` succeeded with `iid` matching `U` and returned an owning reference.
        unsafe { ComPtr::from_raw(out as *mut U) }.ok_or(crate::types::E_NOINTERFACE)
    }
}

impl<T: ComInterface> Drop for ComPtr<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid owning COM pointer whose vtable begins with `IUnknownVtbl`.
        unsafe {
            let vtbl = *(self.ptr.as_ptr() as *const *const IUnknownVtbl);
            ((*vtbl).release)(self.ptr.as_ptr() as *mut _);
        }
    }
}
