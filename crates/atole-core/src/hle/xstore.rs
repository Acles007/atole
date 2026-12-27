//! XStore as an offline console answers it: the game's own licence is
//! local and active (a full, owned game); the user owns no add-ons but
//! those named in `ATOLE_OWNED` (legacy `LARP_OWNED`: durables the user
//! bought on their console account, whose licences are then valid); what
//! needs the store service (catalog, consumables, purchase and update
//! pages, collection ids, update checks) fails with the documented store
//! network error.
//!
//! Ported from upstream `VODKA` (`larp-hle::modules::xstore`).
//! Hito 2 simplification: the manifest title store id is not tracked yet,
//! so the game licence's SKU store id stays all zeros and
//! `package_identifier` answers `NO_PACKAGE` for every store id.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xasync::{self, AsyncBlock, E_ILLEGAL_METHOD_CALL};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};
use super::xpackage;
use crate::logging;

pub const PROVIDER: Guid = Guid::new(
    0x0dd1_12ac,
    0x7c24,
    0x448c,
    [0xb9, 0x2b, 0x39, 0x60, 0xfb, 0x5b, 0xd3, 0x0c],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the 2020 order.
pub const IID_2026: Guid = Guid::new(
    0xb09d_803c,
    0x2414,
    0x4a05,
    [0x82, 0xc6, 0x66, 0xdf, 0xdc, 0x9e, 0x9a, 0x44],
);
/// The same table extended by durables licensing (0x238, 0x240).
pub const DURABLES_IID: Guid = Guid::new(
    0x2d42_fea5,
    0xe71d,
    0x4b76,
    [0x97, 0xcd, 0xc5, 0x0a, 0xfb, 0xb3, 0xae, 0x5d],
);

pub static OBJECT: Object = Object::new("store", &VTABLE);
pub const INTERFACES: &[Interface] = &[
    (PROVIDER, IID_2026, &OBJECT),
    (PROVIDER, DURABLES_IID, &OBJECT),
];

/// The documented "failed to communicate with the store network".
pub const NETWORK_ERROR: HRESULT = 0x8924_5301_u32 as i32;

type This = *const Object;
type Handle = *const c_void;

/// Contexts and product queries hold nothing (queries are always empty),
/// so their handles are fixed addresses. A licence handle says whether it
/// is valid by which address it is.
static CONTEXT: u8 = 0;
static QUERY: u8 = 0;
static VALID: u8 = 0;
static INVALID: u8 = 0;
fn handle(of: &'static u8) -> Handle {
    (of as *const u8).cast()
}

/// Identifies our calls on a block: one per result shape.
static FAILED: u8 = 0;
static QUERY_CALL: u8 = 0;
static LICENSE_CALL: u8 = 0;
static GAME_LICENSE: u8 = 0;

/// Manifest title store id is not tracked yet; wire it here when it is.
fn title_store_id() -> &'static str {
    ""
}

fn offline(block: *mut AsyncBlock, what: &str) -> HRESULT {
    logging::debug(format_args!("stage=xstore_offline what=\"{what}\""));
    xasync::finished(block, (&raw const FAILED).cast(), NETWORK_ERROR)
}
/// The result functions of calls that failed: their status.
extern "system" fn status(_: This, block: *mut AsyncBlock) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn create_context(_: This, _user: *const c_void, out: *mut Handle) -> HRESULT {
    put(out, handle(&CONTEXT))
}
extern "system" fn close(_: This, _: Handle) {}

extern "system" fn associated_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "associated products")
}

/// The user owns no add-ons: an empty query.
extern "system" fn entitled_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished_with(
        block,
        (&raw const QUERY_CALL).cast(),
        Ok(xasync::bytes(handle(&QUERY))),
    )
}
extern "system" fn query_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const QUERY_CALL).cast(), out)
}
/// Empty, so the callback never runs.
extern "system" fn enumerate_products(
    _: This,
    _: Handle,
    _: *mut c_void,
    _: *const c_void,
) -> HRESULT {
    S_OK
}
extern "system" fn has_more_pages(_: This, _: Handle) -> bool {
    false
}
/// There is no next page to ask for.
extern "system" fn next_page_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    xasync::finished(block, (&raw const QUERY_CALL).cast(), E_ILLEGAL_METHOD_CALL)
}

fn license_for(owned: bool, block: *mut AsyncBlock) -> HRESULT {
    let license = handle(if owned { &VALID } else { &INVALID });
    xasync::finished_with(
        block,
        (&raw const LICENSE_CALL).cast(),
        Ok(xasync::bytes(license)),
    )
}
/// Only the game's own package is installed, so only its licence is valid.
extern "system" fn license_for_package_async(
    _: This,
    _: Handle,
    package: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let ours = text(package).is_some_and(|p| p == xpackage::identifier());
    license_for(ours, block)
}
/// The store ids of add-ons the user owns on their console account
/// (`ATOLE_OWNED`, legacy `LARP_OWNED`: ids separated by commas, as the
/// store names them). Not set: none, as before. Only durables named here
/// get a valid licence; nothing is granted by pattern or to every id asked.
fn owned_ids() -> &'static [String] {
    static OWNED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OWNED.get_or_init(|| {
        let ids: Vec<String> = logging::env_value("ATOLE_OWNED", "LARP_OWNED")
            .and_then(|v| v.into_string().ok())
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect();
        logging::info(format_args!("stage=xstore_owned owned={ids:?}"));
        ids
    })
}

/// A durable's licence is valid if the user owns it ([`owned_ids`]). Every
/// id asked is said once, with the answer, so the ids a title asks for can
/// be read from the log.
extern "system" fn license_for_durables_async(
    _: This,
    _: Handle,
    store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let id = text(store_id).unwrap_or_default();
    let owned = owned_ids().iter().any(|o| o.eq_ignore_ascii_case(&id));
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.iter().any(|s| s.eq_ignore_ascii_case(&id)) {
        said.push(id.to_string());
        logging::info(format_args!(
            "stage=xstore_durable_license store_id=\"{id}\" owned={owned}"
        ));
    }
    drop(said);
    license_for(owned, block)
}
extern "system" fn license_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const LICENSE_CALL).cast(), out)
}
extern "system" fn is_license_valid(_: This, license: Handle) -> bool {
    license == handle(&VALID)
}

/// The game licence, as the public API lays it out.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GameLicense {
    pub sku_store_id: [u8; 18],
    pub is_active: bool,
    pub is_trial_owned_by_this_user: bool,
    pub is_disc_license: bool,
    pub is_trial: bool,
    pub trial_seconds_remaining: u32,
    pub trial_unique_id: [u8; 64],
    pub expiration: i64,
}

/// A full, active licence for the game's SKU (`<store id>/0010`, the
/// store's first SKU), not a trial, without expiry. The SKU id stays empty
/// while [`title_store_id`] is unknown.
fn game_license() -> GameLicense {
    let mut sku = [0u8; 18];
    let store_id = title_store_id();
    if !store_id.is_empty() {
        let id = format!("{store_id}/0010");
        let len = id.len().min(sku.len() - 1);
        sku[..len].copy_from_slice(&id.as_bytes()[..len]);
    }
    GameLicense {
        sku_store_id: sku,
        is_active: true,
        is_trial_owned_by_this_user: false,
        is_disc_license: false,
        is_trial: false,
        trial_seconds_remaining: 0,
        trial_unique_id: [0; 64],
        expiration: 0,
    }
}

extern "system" fn game_license_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    let license = xasync::bytes(game_license());
    xasync::finished_with(block, (&raw const GAME_LICENSE).cast(), Ok(license))
}
extern "system" fn game_license_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut GameLicense,
) -> HRESULT {
    xasync::result(block, (&raw const GAME_LICENSE).cast(), out)
}

extern "system" fn consumable_balance_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable balance")
}
extern "system" fn report_fulfillment_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _quantity: u32,
    _tracking_id: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable fulfillment")
}
/// Collections and purchase ids alike.
extern "system" fn user_id_async(
    _: This,
    _: Handle,
    _ticket: *const c_char,
    _publisher_user_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "user store id")
}
extern "system" fn size_status(_: This, block: *mut AsyncBlock, _out: *mut usize) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn string_status(
    _: This,
    block: *mut AsyncBlock,
    _: usize,
    _: *mut c_char,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn count_status(_: This, block: *mut AsyncBlock, _out: *mut u32) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn array_status(
    _: This,
    block: *mut AsyncBlock,
    _: u32,
    _: *mut c_void,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn purchase_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _name: *const c_char,
    _json: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "purchase page")
}
extern "system" fn product_page_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "product page")
}
extern "system" fn redeem_ui_async(
    _: This,
    _: Handle,
    _token: *const c_char,
    _allowed: *const *const c_char,
    _allowed_count: usize,
    _disallow_csv: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "redeem page")
}
extern "system" fn updates_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "update check")
}
/// Installing updates or packages by id alike.
extern "system" fn install_async(
    _: This,
    _: Handle,
    _ids: *const *const c_char,
    _count: usize,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "package download")
}

/// The game's own store id maps to its installation; nothing else is
/// installed. The title store id is unknown yet, so every store id maps to
/// no package.
extern "system" fn package_identifier(
    _: This,
    store_id: *const c_char,
    size: usize,
    buffer: *mut u8,
) -> HRESULT {
    let title_store_id = title_store_id();
    match text(store_id) {
        Some(id) if !title_store_id.is_empty() && id == title_store_id => {
            put_string(&xpackage::identifier(), size, buffer, std::ptr::null_mut())
        }
        _ => xpackage::NO_PACKAGE,
    }
}

/// Licences never change offline, so these callbacks never run.
extern "system" fn register(
    _: This,
    _: Handle,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _: Handle, _token: u64, _wait: bool) -> bool {
    true
}

static VTABLE: Methods<76> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_context as *const (),             // 0x18
    close as *const (),                      // 0x20
    associated_products_async as *const (),  // 0x28
    query_result as *const (),               // 0x30
    missing::<7> as *const (),               // 0x38 products by id
    missing::<8> as *const (),               // 0x40
    entitled_products_async as *const (),    // 0x48
    query_result as *const (),               // 0x50
    missing::<11> as *const (),              // 0x58 product for the game
    missing::<12> as *const (),              // 0x60
    missing::<13> as *const (),              // 0x68 product for a package
    missing::<14> as *const (),              // 0x70
    enumerate_products as *const (),         // 0x78
    has_more_pages as *const (),             // 0x80
    next_page_async as *const (),            // 0x88
    query_result as *const (),               // 0x90
    close as *const (),                      // 0x98 a product query
    license_for_package_async as *const (),  // 0xa0
    license_result as *const (),             // 0xa8
    is_license_valid as *const (),           // 0xb0
    close as *const (),                      // 0xb8 a licence
    missing::<24> as *const (),              // 0xc0 can acquire for store id
    missing::<25> as *const (),              // 0xc8
    missing::<26> as *const (),              // 0xd0 can acquire for package
    missing::<27> as *const (),              // 0xd8
    game_license_async as *const (),         // 0xe0
    game_license_result as *const (),        // 0xe8
    missing::<30> as *const (),              // 0xf0 add-on licences
    missing::<31> as *const (),              // 0xf8
    missing::<32> as *const (),              // 0x100
    consumable_balance_async as *const (),   // 0x108
    status as *const (),                     // 0x110
    report_fulfillment_async as *const (),   // 0x118
    missing::<36> as *const (),              // 0x120
    user_id_async as *const (),              // 0x128 collections id
    size_status as *const (),                // 0x130
    string_status as *const (),              // 0x138
    user_id_async as *const (),              // 0x140 purchase id
    size_status as *const (),                // 0x148
    string_status as *const (),              // 0x150
    missing::<43> as *const (),              // 0x158 licence token
    missing::<44> as *const (),              // 0x160
    missing::<45> as *const (),              // 0x168
    missing::<46> as *const (),              // 0x170
    missing::<47> as *const (),              // 0x178
    missing::<48> as *const (),              // 0x180
    purchase_ui_async as *const (),          // 0x188
    missing::<50> as *const (),              // 0x190
    missing::<51> as *const (),              // 0x198 rate and review
    missing::<52> as *const (),              // 0x1a0
    redeem_ui_async as *const (),            // 0x1a8
    missing::<54> as *const (),              // 0x1b0
    updates_async as *const (),              // 0x1b8
    count_status as *const (),               // 0x1c0
    array_status as *const (),               // 0x1c8
    missing::<58> as *const (),              // 0x1d0 download updates
    missing::<59> as *const (),              // 0x1d8
    install_async as *const (),              // 0x1e0 updates
    status as *const (),                     // 0x1e8
    install_async as *const (),              // 0x1f0 packages by store id
    count_status as *const (),               // 0x1f8
    array_status as *const (),               // 0x200
    package_identifier as *const (),         // 0x208
    register as *const (),                   // 0x210 game licence changed
    unregister as *const (),                 // 0x218
    register as *const (),                   // 0x220 package licence lost
    unregister as *const (),                 // 0x228
    missing::<70> as *const (),              // 0x230
    license_for_durables_async as *const (), // 0x238
    license_result as *const (),             // 0x240
    missing::<73> as *const (),              // 0x248 associated products page
    missing::<74> as *const (),              // 0x250
    product_page_ui_async as *const (),      // 0x258
]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::test_support::lock_globals;
    use crate::hle::xgameruntime::QueryApiImpl;
    use std::ffi::CString;

    fn block() -> AsyncBlock {
        AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    #[test]
    fn query_dispatch_resolves_both_interfaces() {
        let _guard = lock_globals();
        let expected = (&raw const OBJECT).cast_mut().cast::<c_void>();
        for iid in [IID_2026, DURABLES_IID] {
            let mut out = std::ptr::dangling_mut::<c_void>();
            assert_eq!(QueryApiImpl(&PROVIDER, &iid, &mut out), S_OK);
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn licence_is_valid_only_for_our_package() {
        let _guard = lock_globals();
        let ours = CString::new(xpackage::identifier()).unwrap();
        let other = CString::new("00000001").unwrap();

        let mut ok_block = block();
        assert_eq!(
            license_for_package_async(
                std::ptr::null(),
                std::ptr::null(),
                ours.as_ptr(),
                &mut ok_block,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut ok_block, false), S_OK);
        let mut ok_license: Handle = std::ptr::null();
        assert_eq!(
            license_result(std::ptr::null(), &mut ok_block, &mut ok_license),
            S_OK
        );
        assert!(is_license_valid(std::ptr::null(), ok_license));

        let mut bad_block = block();
        assert_eq!(
            license_for_package_async(
                std::ptr::null(),
                std::ptr::null(),
                other.as_ptr(),
                &mut bad_block,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut bad_block, false), S_OK);
        let mut bad_license: Handle = std::ptr::null();
        assert_eq!(
            license_result(std::ptr::null(), &mut bad_block, &mut bad_license),
            S_OK
        );
        assert!(!is_license_valid(std::ptr::null(), bad_license));
    }

    #[test]
    fn game_licence_is_active_and_has_no_sku_id_yet() {
        let _guard = lock_globals();
        let mut b = block();
        assert_eq!(
            game_license_async(std::ptr::null(), std::ptr::null(), &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, false), S_OK);
        let mut out = GameLicense {
            sku_store_id: [1; 18],
            is_active: false,
            is_trial_owned_by_this_user: true,
            is_disc_license: true,
            is_trial: true,
            trial_seconds_remaining: 1,
            trial_unique_id: [1; 64],
            expiration: 1,
        };
        assert_eq!(
            game_license_result(std::ptr::null(), &mut b, &mut out),
            S_OK
        );
        assert!(out.is_active);
        assert!(!out.is_trial_owned_by_this_user);
        assert!(!out.is_disc_license);
        assert!(!out.is_trial);
        assert_eq!(out.trial_seconds_remaining, 0);
        assert_eq!(out.trial_unique_id, [0; 64]);
        assert_eq!(out.expiration, 0);
        assert_eq!(out.sku_store_id, [0; 18]);
    }

    #[test]
    fn entitled_products_completes_with_empty_query() {
        let _guard = lock_globals();
        let mut b = block();
        assert_eq!(
            entitled_products_async(std::ptr::null(), std::ptr::null(), 0, 0, &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, false), S_OK);
        let mut out: Handle = std::ptr::null();
        assert_eq!(
            query_result(std::ptr::null(), &mut b, &mut out),
            S_OK
        );
        assert_eq!(out, handle(&QUERY));
    }

    #[test]
    fn offline_calls_fail_with_network_error() {
        let _guard = lock_globals();
        let mut b = block();
        assert_eq!(
            associated_products_async(std::ptr::null(), std::ptr::null(), 0, 0, &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, false), NETWORK_ERROR);

        let mut b = block();
        assert_eq!(
            consumable_balance_async(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, false), NETWORK_ERROR);

        let mut b = block();
        assert_eq!(
            updates_async(std::ptr::null(), std::ptr::null(), &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, false), NETWORK_ERROR);
    }

    #[test]
    fn empty_enumeration_has_no_more_pages_and_missing_slots_are_not_implemented() {
        let _guard = lock_globals();
        assert_eq!(
            enumerate_products(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ),
            S_OK
        );
        assert!(!has_more_pages(std::ptr::null(), std::ptr::null()));
        assert_eq!(missing::<7>(&OBJECT), xasync::E_NOTIMPL);
        assert_eq!(missing::<70>(&OBJECT), xasync::E_NOTIMPL);
    }

    #[test]
    fn package_identifier_and_context_registration_are_local() {
        let _guard = lock_globals();
        let id = CString::new("0000000000000000").unwrap();
        let mut buffer = [0u8; 64];
        assert_eq!(
            package_identifier(
                std::ptr::null(),
                id.as_ptr(),
                buffer.len(),
                buffer.as_mut_ptr(),
            ),
            xpackage::NO_PACKAGE
        );
        assert_eq!(
            package_identifier(
                std::ptr::null(),
                std::ptr::null(),
                buffer.len(),
                buffer.as_mut_ptr(),
            ),
            xpackage::NO_PACKAGE
        );

        let mut context: Handle = std::ptr::null();
        assert_eq!(
            create_context(
                std::ptr::null(),
                std::ptr::null(),
                &mut context,
            ),
            S_OK
        );
        assert_eq!(context, handle(&CONTEXT));
        close(std::ptr::null(), context);

        let mut registration = 0u64;
        assert_eq!(
            register(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                &mut registration,
            ),
            S_OK
        );
        assert!(registration > 0);
        assert!(unregister(
            std::ptr::null(),
            std::ptr::null(),
            registration,
            true
        ));
    }
}
