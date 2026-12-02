//! Extended MAPI contents-table bindings for the spam auto-cleanup worker.
//!
//! The cleanup worker (Phase 2 of the spam-cleanup UI-freeze fix) must not
//! open a `MailItem` per message. Instead it reads a restricted contents table
//! of the spam folder and deletes expired messages in chunks.
//!
//! This module provides:
//!
//! - Raw vtable bindings for `IMAPITable` (`SetColumns`, `Restrict`,
//!   `QueryRows`, `GetRowCount`, `SeekRow`) and the `IMAPIFolder` methods used
//!   by cleanup (`GetContentsTable` with `MAPI_DEFERRED_ERRORS`,
//!   `DeleteMessages` with an `ENTRYLIST`, `GetIDsFromNames`).
//! - [`DeliveryTimeRestriction`]: an owned `SRestriction` tree equivalent to
//!   `PR_MESSAGE_DELIVERY_TIME <= cutoff OR NOT EXIST(PR_MESSAGE_DELIVERY_TIME)`.
//! - `FILETIME` <-> Unix seconds helpers.
//! - [`ContentsTable`]: RAII owner of the table and folder pointers.
//!
//! # Requirements
//!
//! - Req 2.1, 2.2, 2.5: bounded work, no per-item COM objects, cancellable
//! - Req 3.1, 3.2, 3.3: same retention semantics (cleanup timestamp first,
//!   delivery time fallback, skip when neither is available)

#![cfg(target_os = "windows")]

use std::ffi::c_void;

use crate::errors::MsgStoreError;
use crate::folder::{
    map_mapi_error, release_com, IMAPIFolderVtbl, MAPIFreeBuffer, SBinary, SBinaryArray, SPropTagArray,
    SPropValue, SRowSet, MAPI_DEFERRED_ERRORS, PR_ENTRYID, PT_LONG, PT_STRING8, PT_UNICODE, S_OK,
};

// ─── Constants ───────────────────────────────────────────────────────────────

/// `PR_MESSAGE_DELIVERY_TIME` (`PT_SYSTIME`): the received time.
pub const PR_MESSAGE_DELIVERY_TIME: u32 = 0x0E06_0040;

/// Property id of `PR_MESSAGE_DELIVERY_TIME` (tag without the type).
const PROP_ID_DELIVERY_TIME: u32 = 0x0E06;

/// `PT_SYSTIME` property type.
pub const PT_SYSTIME: u32 = 0x0040;
/// `PT_I8` property type.
const PT_I8: u32 = 0x0014;
/// `PT_DOUBLE` property type.
const PT_DOUBLE: u32 = 0x0005;

/// Name of the named property holding the cleanup timestamp.
pub const CLEANUP_TIMESTAMP_NAME: &str = "SpamBayesCleanupTimestamp";

/// `PS_PUBLIC_STRINGS` GUID {00020329-0000-0000-C000-000000000046}.
const PS_PUBLIC_STRINGS: [u8; 16] = [
    0x29, 0x03, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// `MNID_STRING`: the named property is identified by a Unicode string.
const MNID_STRING: u32 = 1;

/// `SRestriction` types.
const RES_OR: u32 = 1;
const RES_NOT: u32 = 2;
const RES_PROPERTY: u32 = 4;
const RES_EXIST: u32 = 8;

/// `RELOP_LE`: less than or equal.
const RELOP_LE: u32 = 1;

/// `BOOKMARK_BEGINNING` for `SeekRow`.
pub const BOOKMARK_BEGINNING: u32 = 0;

/// Seconds between 1601-01-01 (`FILETIME` epoch) and 1970-01-01 (Unix epoch).
const FILETIME_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
/// `FILETIME` ticks (100 ns) per second.
const FILETIME_TICKS_PER_SEC: i64 = 10_000_000;

// ─── FILETIME helpers ────────────────────────────────────────────────────────

/// Convert Unix seconds to a `FILETIME` value (100 ns ticks since 1601).
///
/// Returns `None` when the value is before 1601 or overflows.
#[must_use]
pub fn unix_to_filetime(unix_secs: i64) -> Option<u64> {
    let secs = unix_secs.checked_add(FILETIME_UNIX_EPOCH_SECS)?;
    let ticks = secs.checked_mul(FILETIME_TICKS_PER_SEC)?;
    u64::try_from(ticks).ok()
}

/// Convert a `FILETIME` value to Unix seconds (rounded toward negative infinity).
#[must_use]
pub fn filetime_to_unix(filetime: u64) -> i64 {
    let secs = i64::try_from(filetime / FILETIME_TICKS_PER_SEC.unsigned_abs()).unwrap_or(i64::MAX);
    secs - FILETIME_UNIX_EPOCH_SECS
}

// ─── Restriction structures ──────────────────────────────────────────────────

/// `SPropValue` carrying a `PT_SYSTIME` value (layout-compatible with `SPropValue`).
#[repr(C)]
struct SPropValueFileTime {
    ul_prop_tag: u32,
    dw_align_pad: u32,
    filetime: u64,
    unused: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SAndOrRestriction {
    c_res: u32,
    lp_res: *mut SRestriction,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SNotRestriction {
    ul_reserved: u32,
    lp_res: *mut SRestriction,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SExistRestriction {
    ul_reserved1: u32,
    ul_prop_tag: u32,
    ul_reserved2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SPropertyRestriction {
    relop: u32,
    ul_prop_tag: u32,
    lp_prop: *mut SPropValueFileTime,
}

#[repr(C)]
#[derive(Clone, Copy)]
union SRestrictionUnion {
    or: SAndOrRestriction,
    not: SNotRestriction,
    exist: SExistRestriction,
    prop: SPropertyRestriction,
}

/// MAPI `SRestriction`.
#[repr(C)]
pub struct SRestriction {
    rt: u32,
    res: SRestrictionUnion,
}

/// Owned restriction tree:
/// `RES_OR( RES_PROPERTY(PR_MESSAGE_DELIVERY_TIME <= cutoff),
///          RES_NOT(RES_EXIST(PR_MESSAGE_DELIVERY_TIME)) )`.
///
/// All nodes live in `Box`es so the internal pointers stay valid when this
/// value is moved. Pass [`DeliveryTimeRestriction::as_ptr`] to `Restrict`.
pub struct DeliveryTimeRestriction {
    root: Box<SRestriction>,
    // The fields below are only held to keep the memory the root points to alive.
    _children: Box<[SRestriction; 2]>,
    _exist: Box<SRestriction>,
    _value: Box<SPropValueFileTime>,
}

impl DeliveryTimeRestriction {
    /// Build the restriction for messages delivered at or before `cutoff_unix`
    /// (Unix seconds) or having no delivery time at all.
    ///
    /// Returns `None` when `cutoff_unix` cannot be represented as a `FILETIME`.
    #[must_use]
    pub fn new(cutoff_unix: i64) -> Option<Self> {
        let filetime = unix_to_filetime(cutoff_unix)?;
        let mut value = Box::new(SPropValueFileTime {
            ul_prop_tag: PR_MESSAGE_DELIVERY_TIME,
            dw_align_pad: 0,
            filetime,
            unused: 0,
        });
        let mut exist = Box::new(SRestriction {
            rt: RES_EXIST,
            res: SRestrictionUnion {
                exist: SExistRestriction {
                    ul_reserved1: 0,
                    ul_prop_tag: PR_MESSAGE_DELIVERY_TIME,
                    ul_reserved2: 0,
                },
            },
        });
        let le = SRestriction {
            rt: RES_PROPERTY,
            res: SRestrictionUnion {
                prop: SPropertyRestriction {
                    relop: RELOP_LE,
                    ul_prop_tag: PR_MESSAGE_DELIVERY_TIME,
                    lp_prop: &raw mut *value,
                },
            },
        };
        let not = SRestriction {
            rt: RES_NOT,
            res: SRestrictionUnion {
                not: SNotRestriction {
                    ul_reserved: 0,
                    lp_res: &raw mut *exist,
                },
            },
        };
        let mut children = Box::new([le, not]);
        let root = Box::new(SRestriction {
            rt: RES_OR,
            res: SRestrictionUnion {
                or: SAndOrRestriction {
                    c_res: 2,
                    lp_res: children.as_mut_ptr(),
                },
            },
        });
        Some(Self {
            root,
            _children: children,
            _exist: exist,
            _value: value,
        })
    }

    /// Pointer suitable for `IMAPITable::Restrict`. Valid while `self` lives.
    #[must_use]
    pub fn as_ptr(&self) -> *const SRestriction {
        &raw const *self.root
    }
}

// ─── Row model ───────────────────────────────────────────────────────────────

/// One row read from the cleanup contents table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupRow {
    /// Raw `PR_ENTRYID` of the message.
    pub entry_id: Vec<u8>,
    /// `PR_MESSAGE_DELIVERY_TIME` as Unix seconds, if present.
    pub delivery_unix: Option<i64>,
    /// `SpamBayesCleanupTimestamp` as Unix seconds, if present.
    pub cleanup_unix: Option<i64>,
}

impl CleanupRow {
    /// Timestamp used for the age rule: the cleanup timestamp first, then the
    /// delivery time. `None` means the message must be skipped.
    #[must_use]
    pub fn age_timestamp(&self) -> Option<i64> {
        self.cleanup_unix.or(self.delivery_unix)
    }
}

// ─── Vtables ─────────────────────────────────────────────────────────────────

/// `MAPINAMEID`.
#[repr(C)]
struct MapiNameId {
    lp_guid: *const [u8; 16],
    ul_kind: u32,
    lpwstr_name: *const u16,
}

/// `IMAPIProp` slice of the folder vtable that includes `GetIDsFromNames`.
#[repr(C)]
struct PropVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_last_error: *const c_void,
    save_changes: *const c_void,
    get_props: *const c_void,
    get_prop_list: *const c_void,
    open_property: *const c_void,
    set_props: *const c_void,
    delete_props: *const c_void,
    copy_to: *const c_void,
    copy_props: *const c_void,
    get_names_from_ids: *const c_void,
    get_ids_from_names: unsafe extern "system" fn(
        this: *mut c_void,
        count: u32,
        guids: *const *const [u8; 16],
        names: *const *const MapiNameId,
        flags: u32,
        tags: *mut *mut SPropTagArray,
    ) -> i32,
}

/// Fully typed `IMAPITable` vtable.
#[repr(C)]
struct TableVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_last_error: *const c_void,    // 3
    advise: *const c_void,            // 4
    unadvise: *const c_void,          // 5
    get_status: *const c_void,        // 6
    set_columns: unsafe extern "system" fn(
        this: *mut c_void,
        tags: *const SPropTagArray,
        flags: u32,
    ) -> i32, // 7
    query_columns: *const c_void,     // 8
    get_row_count: unsafe extern "system" fn(this: *mut c_void, flags: u32, count: *mut u32) -> i32, // 9
    seek_row: unsafe extern "system" fn(
        this: *mut c_void,
        bookmark: u32,
        offset: i32,
        sought: *mut i32,
    ) -> i32, // 10
    seek_row_approx: *const c_void,   // 11
    query_position: *const c_void,    // 12
    find_row: *const c_void,          // 13
    restrict: unsafe extern "system" fn(
        this: *mut c_void,
        restriction: *const SRestriction,
        flags: u32,
    ) -> i32, // 14
    create_bookmark: *const c_void,   // 15
    free_bookmark: *const c_void,     // 16
    sort_table: *const c_void,        // 17
    query_sort_order: *const c_void,  // 18
    query_rows: unsafe extern "system" fn(
        this: *mut c_void,
        count: i32,
        flags: u32,
        rows: *mut *mut SRowSet,
    ) -> i32, // 19
}

#[repr(C)]
struct VtblObj<T> {
    vtbl: *const T,
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Build a `SPropTagArray` backing buffer (`[count, tag0, tag1, ...]`).
fn tag_array(tags: &[u32]) -> Vec<u32> {
    let mut buf = Vec::with_capacity(tags.len() + 1);
    buf.push(tags.len() as u32);
    buf.extend_from_slice(tags);
    buf
}

/// Frees a MAPI-allocated buffer on drop.
struct MapiBuffer(*mut c_void);

impl Drop for MapiBuffer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was allocated by MAPI and is freed exactly once.
            unsafe {
                MAPIFreeBuffer(self.0);
            }
        }
    }
}

/// Resolve the `SpamBayesCleanupTimestamp` named property to a property id
/// (without type) on the given folder. Returns `None` when it does not exist
/// in the store (`MAPI_E_NOT_FOUND`) or on any failure.
///
/// # Safety
///
/// `folder` must be a valid `IMAPIFolder` pointer.
#[must_use]
pub unsafe fn resolve_cleanup_timestamp_id(folder: *mut c_void) -> Option<u32> {
    if folder.is_null() {
        return None;
    }
    let name_wide: Vec<u16> = CLEANUP_TIMESTAMP_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let guid = PS_PUBLIC_STRINGS;
    let name_id = MapiNameId {
        lp_guid: &raw const guid,
        ul_kind: MNID_STRING,
        lpwstr_name: name_wide.as_ptr(),
    };
    let names: [*const MapiNameId; 1] = [&raw const name_id];
    let guids: [*const [u8; 16]; 1] = [&raw const guid];
    let mut tags: *mut SPropTagArray = std::ptr::null_mut();

    let obj = folder.cast::<VtblObj<PropVtbl>>();
    // flags = 0: do not create the property if it does not exist.
    let hr = ((*(*obj).vtbl).get_ids_from_names)(folder, 1, guids.as_ptr(), names.as_ptr(), 0, &raw mut tags);
    let _guard = MapiBuffer(tags.cast::<c_void>());
    if hr != S_OK || tags.is_null() || (*tags).c_values < 1 {
        return None;
    }
    let tag = (*tags).aul_prop_tag[0];
    // A failed lookup yields PT_ERROR (0x000A) in the type bits.
    if tag & 0xFFFF == 0x000A {
        return None;
    }
    Some(tag >> 16)
}

/// Read a time/number column into Unix seconds.
///
/// # Safety
///
/// `prop` must point to a valid `SPropValue`.
unsafe fn read_unix_seconds(prop: *const SPropValue, from_filetime: bool) -> Option<i64> {
    let tag = (*prop).ul_prop_tag;
    let value_ptr = (&raw const (*prop).value).cast::<u8>();
    match tag & 0xFFFF {
        PT_SYSTIME => {
            let ft = value_ptr.cast::<u64>().read_unaligned();
            // A zero FILETIME means "not set".
            (from_filetime && ft != 0).then(|| filetime_to_unix(ft))
        }
        PT_I8 => Some(value_ptr.cast::<i64>().read_unaligned()),
        PT_LONG => Some(i64::from(value_ptr.cast::<i32>().read_unaligned())),
        PT_DOUBLE => Some(value_ptr.cast::<f64>().read_unaligned() as i64),
        PT_UNICODE => {
            let p = (*prop).value.lpszW;
            if p.is_null() {
                return None;
            }
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                .trim()
                .parse::<i64>()
                .ok()
        }
        PT_STRING8 => {
            let p = (*prop).value.lpszA;
            if p.is_null() {
                return None;
            }
            std::ffi::CStr::from_ptr(p.cast::<std::ffi::c_char>())
                .to_string_lossy()
                .trim()
                .parse::<i64>()
                .ok()
        }
        _ => None, // PT_ERROR / PT_NULL: property absent on this row
    }
}

// ─── ContentsTable ───────────────────────────────────────────────────────────

/// Restricted contents table of the spam folder.
///
/// Owns one reference to the folder and one to the table; both are released
/// in `Drop` (table first, then folder).
pub struct ContentsTable {
    table: *mut c_void,
    folder: *mut c_void,
    /// Column tag for the cleanup timestamp, if resolved.
    cleanup_tag: Option<u32>,
    /// Keeps the restriction memory alive for the lifetime of the table.
    restriction: DeliveryTimeRestriction,
}

// SAFETY: a ContentsTable is created and used by one worker thread; it is only
// moved, never shared. MAPI objects obtained on that thread stay on it.
unsafe impl Send for ContentsTable {}

impl ContentsTable {
    /// Open the contents table of `folder`, restrict it to messages delivered
    /// at or before `cutoff_unix` (or without delivery time), and select the
    /// columns `PR_ENTRYID`, `PR_MESSAGE_DELIVERY_TIME` and, when present in
    /// the store, `SpamBayesCleanupTimestamp`.
    ///
    /// Takes ownership of one reference on `folder`. On error the folder is
    /// released as well.
    ///
    /// # Safety
    ///
    /// `folder` must be a valid `IMAPIFolder` pointer owned by the caller,
    /// and MAPI must be initialised on the current thread.
    pub unsafe fn open(folder: *mut c_void, cutoff_unix: i64) -> Result<Self, MsgStoreError> {
        let Some(restriction) = DeliveryTimeRestriction::new(cutoff_unix) else {
            release_com(folder);
            return Err(MsgStoreError::Mapi {
                hr: 0x8007_0057_u32 as i32,
                message: format!("cutoff {cutoff_unix} is not representable as FILETIME"),
            });
        };

        let cleanup_id = resolve_cleanup_timestamp_id(folder);
        let cleanup_tag = cleanup_id.map(|id| (id << 16) | PT_UNICODE);

        let fvt = (*folder.cast::<VtblObj<IMAPIFolderVtbl>>()).vtbl;
        let mut table: *mut c_void = std::ptr::null_mut();
        let hr = ((*fvt).get_contents_table)(folder, MAPI_DEFERRED_ERRORS, &raw mut table);
        if hr != S_OK || table.is_null() {
            release_com(folder);
            return Err(map_mapi_error(hr, "GetContentsTable"));
        }

        // From here the struct owns both pointers; Drop cleans up on error.
        let this = Self {
            table,
            folder,
            cleanup_tag,
            restriction,
        };
        let tvt = this.vtbl();

        let mut columns = vec![PR_ENTRYID, PR_MESSAGE_DELIVERY_TIME];
        if let Some(tag) = cleanup_tag {
            columns.push(tag);
        }
        let cols = tag_array(&columns);
        let hr = ((*tvt).set_columns)(table, cols.as_ptr().cast::<SPropTagArray>(), 0);
        if hr != S_OK {
            return Err(map_mapi_error(hr, "IMAPITable::SetColumns"));
        }
        let hr = ((*tvt).restrict)(table, this.restriction.as_ptr(), 0);
        if hr != S_OK {
            return Err(map_mapi_error(hr, "IMAPITable::Restrict"));
        }
        Ok(this)
    }

    unsafe fn vtbl(&self) -> *const TableVtbl {
        (*self.table.cast::<VtblObj<TableVtbl>>()).vtbl
    }

    /// Whether the `SpamBayesCleanupTimestamp` column is available.
    #[must_use]
    pub fn has_cleanup_column(&self) -> bool {
        self.cleanup_tag.is_some()
    }

    /// Number of rows matching the restriction.
    pub fn row_count(&self) -> Result<u32, MsgStoreError> {
        let mut count = 0u32;
        // SAFETY: table is a valid IMAPITable for the lifetime of self.
        let hr = unsafe { ((*self.vtbl()).get_row_count)(self.table, 0, &raw mut count) };
        if hr != S_OK {
            return Err(map_mapi_error(hr, "IMAPITable::GetRowCount"));
        }
        Ok(count)
    }

    /// Move the cursor by `offset` rows from `BOOKMARK_BEGINNING`.
    /// Returns the number of rows actually moved.
    pub fn seek_row_from_start(&self, offset: i32) -> Result<i32, MsgStoreError> {
        let mut sought = 0i32;
        // SAFETY: table is valid; `sought` outlives the call.
        let hr = unsafe { ((*self.vtbl()).seek_row)(self.table, BOOKMARK_BEGINNING, offset, &raw mut sought) };
        if hr != S_OK {
            return Err(map_mapi_error(hr, "IMAPITable::SeekRow"));
        }
        Ok(sought)
    }

    /// Read up to `max_rows` rows from the current cursor position.
    /// An empty result means the table is exhausted.
    pub fn query_rows(&self, max_rows: u32) -> Result<Vec<CleanupRow>, MsgStoreError> {
        let mut rows: *mut SRowSet = std::ptr::null_mut();
        // SAFETY: table is valid; the row set is freed by `_guard`.
        unsafe {
            let hr = ((*self.vtbl()).query_rows)(self.table, max_rows as i32, 0, &raw mut rows);
            let _guard = MapiBuffer(rows.cast::<c_void>());
            if hr != S_OK {
                return Err(map_mapi_error(hr, "IMAPITable::QueryRows"));
            }
            if rows.is_null() {
                return Ok(Vec::new());
            }
            let n = (*rows).c_rows as usize;
            let row_ptr = (&raw const (*rows).a_row).cast::<crate::folder::SRow>();
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let row = row_ptr.add(i);
                let props = (*row).lp_props;
                let count = (*row).c_values as usize;
                if props.is_null() || count < 2 {
                    continue;
                }
                // Column 0: PR_ENTRYID (PT_BINARY). Skip rows where it is an error.
                let eid_prop = props;
                if (*eid_prop).ul_prop_tag & 0xFFFF != 0x0102 {
                    continue;
                }
                let eid = crate::folder::read_binary_prop(eid_prop);
                if eid.is_empty() {
                    continue;
                }
                let delivery_unix = read_unix_seconds(props.add(1), true);
                let cleanup_unix = if self.cleanup_tag.is_some() && count >= 3 {
                    read_unix_seconds(props.add(2), false)
                } else {
                    None
                };
                out.push(CleanupRow {
                    entry_id: eid,
                    delivery_unix,
                    cleanup_unix,
                });
                // Each row's property array is a separate MAPI allocation.
                MAPIFreeBuffer(props.cast::<c_void>());
                (*row.cast_mut()).lp_props = std::ptr::null_mut();
            }
            // Free any property arrays of skipped rows.
            for i in 0..n {
                let row = row_ptr.add(i).cast_mut();
                if !(*row).lp_props.is_null() {
                    MAPIFreeBuffer((*row).lp_props.cast::<c_void>());
                    (*row).lp_props = std::ptr::null_mut();
                }
            }
            Ok(out)
        }
    }

    /// Delete the given messages with `IMAPIFolder::DeleteMessages`.
    ///
    /// The `ENTRYLIST` is built over the caller's byte vectors and is owned by
    /// Rust, so no `MAPIFreeBuffer` is needed for it. Deletion is permanent
    /// from the folder's point of view (the store may move items to
    /// "Deleted Items" depending on provider behaviour for `DeleteMessages`).
    pub fn delete_messages(&self, entry_ids: &[Vec<u8>]) -> Result<(), MsgStoreError> {
        if entry_ids.is_empty() {
            return Ok(());
        }
        let bins: Vec<SBinary> = entry_ids
            .iter()
            .map(|e| SBinary {
                cb: e.len() as u32,
                lpb: e.as_ptr().cast_mut(),
            })
            .collect();
        let list = SBinaryArray {
            c_values: bins.len() as u32,
            lpbin: bins.as_ptr(),
        };
        // SAFETY: folder is valid; `list` and the byte buffers outlive the call.
        let hr = unsafe {
            let fvt = (*self.folder.cast::<VtblObj<IMAPIFolderVtbl>>()).vtbl;
            ((*fvt).delete_messages)(self.folder, &raw const list, 0, std::ptr::null_mut(), 0)
        };
        if hr != S_OK {
            return Err(map_mapi_error(hr, "IMAPIFolder::DeleteMessages"));
        }
        Ok(())
    }
}

impl Drop for ContentsTable {
    fn drop(&mut self) {
        // SAFETY: both pointers were owned by this value and are released once.
        unsafe {
            release_com(self.table);
            release_com(self.folder);
        }
        self.table = std::ptr::null_mut();
        self.folder = std::ptr::null_mut();
    }
}

/// Split entry ids into delete chunks of at most `chunk` entries, preserving
/// order with no loss or duplication. A `chunk` of 0 is treated as 1.
#[must_use]
pub fn chunk_entry_ids(ids: &[Vec<u8>], chunk: usize) -> Vec<&[Vec<u8>]> {
    ids.chunks(chunk.max(1)).collect()
}

// Reference the id constant so it documents the restriction/column pairing.
const _: () = assert!(PR_MESSAGE_DELIVERY_TIME >> 16 == PROP_ID_DELIVERY_TIME);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_epoch_is_unix_zero() {
        assert_eq!(unix_to_filetime(0), Some(116_444_736_000_000_000));
        assert_eq!(filetime_to_unix(116_444_736_000_000_000), 0);
    }

    #[test]
    fn filetime_round_trip() {
        for t in [0_i64, 1, 1_700_000_000, 4_102_444_800, -86_400] {
            assert_eq!(filetime_to_unix(unix_to_filetime(t).unwrap()), t);
        }
    }

    #[test]
    fn filetime_rejects_pre_1601() {
        assert_eq!(unix_to_filetime(-FILETIME_UNIX_EPOCH_SECS - 1), None);
        assert_eq!(unix_to_filetime(i64::MAX), None);
    }

    #[test]
    fn restriction_layout_is_or_of_le_and_not_exist() {
        let r = DeliveryTimeRestriction::new(1_700_000_000).unwrap();
        unsafe {
            let root = &*r.as_ptr();
            assert_eq!(root.rt, RES_OR);
            assert_eq!(root.res.or.c_res, 2);
            let kids = std::slice::from_raw_parts(root.res.or.lp_res, 2);

            assert_eq!(kids[0].rt, RES_PROPERTY);
            let p = kids[0].res.prop;
            assert_eq!(p.relop, RELOP_LE);
            assert_eq!(p.ul_prop_tag, PR_MESSAGE_DELIVERY_TIME);
            assert_eq!((*p.lp_prop).ul_prop_tag, PR_MESSAGE_DELIVERY_TIME);
            assert_eq!((*p.lp_prop).filetime, unix_to_filetime(1_700_000_000).unwrap());

            assert_eq!(kids[1].rt, RES_NOT);
            let inner = &*kids[1].res.not.lp_res;
            assert_eq!(inner.rt, RES_EXIST);
            assert_eq!(inner.res.exist.ul_prop_tag, PR_MESSAGE_DELIVERY_TIME);
        }
    }

    #[test]
    fn restriction_survives_move() {
        let r = DeliveryTimeRestriction::new(100_000).unwrap();
        let boxed = Box::new(r);
        unsafe {
            assert_eq!((*boxed.as_ptr()).rt, RES_OR);
        }
    }

    #[test]
    fn restriction_rejects_unrepresentable_cutoff() {
        assert!(DeliveryTimeRestriction::new(i64::MIN).is_none());
    }

    #[test]
    fn struct_sizes_match_mapi_x64() {
        // Passed singly by pointer, so it only needs to be at least as large.
        assert!(std::mem::size_of::<SPropValueFileTime>() >= std::mem::size_of::<SPropValue>());
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<SRestriction>(), 24);
    }

    #[test]
    fn age_timestamp_prefers_cleanup_then_delivery() {
        let mut row = CleanupRow { entry_id: vec![1], delivery_unix: Some(10), cleanup_unix: Some(20) };
        assert_eq!(row.age_timestamp(), Some(20));
        row.cleanup_unix = None;
        assert_eq!(row.age_timestamp(), Some(10));
        row.delivery_unix = None;
        assert_eq!(row.age_timestamp(), None);
    }

    #[test]
    fn tag_array_has_count_prefix() {
        assert_eq!(tag_array(&[7, 8, 9]), vec![3, 7, 8, 9]);
    }

    #[test]
    fn filetime_known_value_and_sub_second_rounding() {
        // 2023-11-14T22:13:20Z
        assert_eq!(unix_to_filetime(1_700_000_000), Some(133_444_736_000_000_000));
        // One tick before the next second rounds down.
        assert_eq!(filetime_to_unix(133_444_736_000_000_000 + 9_999_999), 1_700_000_000);
    }

    #[test]
    fn restriction_value_is_systime_zero_padded() {
        let r = DeliveryTimeRestriction::new(0).unwrap();
        unsafe {
            let kids = std::slice::from_raw_parts((*r.as_ptr()).res.or.lp_res, 2);
            let v = &*kids[0].res.prop.lp_prop;
            assert_eq!(v.ul_prop_tag & 0xFFFF, PT_SYSTIME);
            assert_eq!(v.filetime, 116_444_736_000_000_000);
        }
    }

    mod chunk_props {
        use super::super::chunk_entry_ids;
        use proptest::prelude::*;

        proptest! {
            /// **Validates: Requirements 2.4, 2.5**
            #[test]
            fn chunker_partitions_without_loss_or_duplication(
                n in 0usize..400,
                chunk in 0usize..150,
            ) {
                let ids: Vec<Vec<u8>> = (0..n).map(|i| (i as u32).to_le_bytes().to_vec()).collect();
                let chunks = chunk_entry_ids(&ids, chunk);
                let limit = chunk.max(1);
                prop_assert!(chunks.iter().all(|c| !c.is_empty() && c.len() <= limit));
                // Only the last chunk may be short.
                prop_assert!(chunks.iter().rev().skip(1).all(|c| c.len() == limit));
                let flat: Vec<Vec<u8>> = chunks.iter().flat_map(|c| c.iter().cloned()).collect();
                prop_assert_eq!(flat, ids);
            }
        }
    }

    #[test]
    fn chunking_partitions_without_loss() {
        let ids: Vec<Vec<u8>> = (0u8..25).map(|i| vec![i]).collect();
        let chunks = chunk_entry_ids(&ids, 10);
        assert_eq!(chunks.len(), 3);
        let flat: Vec<Vec<u8>> = chunks.iter().flat_map(|c| c.iter().cloned()).collect();
        assert_eq!(flat, ids);
        assert_eq!(chunk_entry_ids(&ids, 0).len(), 25);
        assert!(chunk_entry_ids(&[], 5).is_empty());
    }
}
