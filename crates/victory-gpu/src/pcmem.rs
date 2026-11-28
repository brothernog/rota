//! What of ours lies in PC memory the card reads (the census).
//!
//! The system tells only a total for the card's PC-memory segment
//! (`QueryVideoMemoryInfo`, non-local). Here every heap and committed
//! resource we make in PC memory adds its bytes under its kind when made
//! ([`committed`], [`heap`], [`title`]) and takes them away when its last
//! reference goes: a small COM object rides on it as private data, and the
//! object's release is the resource's. Resources placed in a heap are not
//! counted (their heap is, [`heap`]). What the system counts and we do not is what the
//! overlay shows as unaccounted (driver spill, the runtime's own memory).
//!
//! Each count also goes under the line of code that asked for the memory
//! ([`sites`]): the caller of `Host::upload_buffer` and the like
//! (`#[track_caller]`), or the creation itself.
//!
//! The card's own memory is counted the same way under [`Kind::Card`], in
//! no PC total: heaps, and the committed resources of the host-texture and
//! card-buffer makers ([`made`]), against the system's figure for it.
//!
//! Atomics only: a few adds per creation, nothing per frame.

use std::ffi::c_void;
use std::panic::Location;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// What a piece of PC memory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Upload,
    Readback,
    /// A custom heap in the PC pool (`MEMORY_POOL_L0`).
    CustomL0,
    /// Title memory opened for the card (`OpenExistingHeap*`).
    Title,
    /// Any other PC-memory heap.
    Other,
    /// The card's own memory (default, custom in its pool, GPU upload):
    /// counted apart, in no PC total.
    Card,
}

/// The number of PC kinds; the overlay's columns follow [`Kind`]'s order.
pub(crate) const KINDS: usize = 5;
const ALL: [Kind; KINDS + 1] = [Kind::Upload, Kind::Readback, Kind::CustomL0, Kind::Title, Kind::Other, Kind::Card];

static BYTES: [AtomicI64; KINDS + 1] = [const { AtomicI64::new(0) }; KINDS + 1];

/// A line of code that asks for memory.
pub(crate) type Site = &'static Location<'static>;

/// Rows of the census by site; the last one takes every site past the others.
const SITES: usize = 256;

/// Per row: the site and kind as one word (the site's address with the kind
/// in its low bits; 0: free), the bytes held and how many objects hold them.
static SITE_KEY: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_BYTES: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];
static SITE_COUNT: [AtomicI64; SITES] = [const { AtomicI64::new(0) }; SITES];

/// Adds `bytes` (one object's; taken away when negative) under `kind` and
/// site row `row`.
fn add(kind: Kind, bytes: i64, row: usize) {
    BYTES[kind as usize].fetch_add(bytes, Ordering::Relaxed);
    SITE_BYTES[row].fetch_add(bytes, Ordering::Relaxed);
    SITE_COUNT[row].fetch_add(bytes.signum(), Ordering::Relaxed);
}

/// Bytes held now, by PC kind.
pub(crate) fn totals() -> [i64; KINDS] {
    std::array::from_fn(|i| BYTES[i].load(Ordering::Relaxed))
}

/// Bytes of the card's own memory counted now ([`Kind::Card`]).
pub(crate) fn card_total() -> i64 {
    BYTES[Kind::Card as usize].load(Ordering::Relaxed)
}

/// The row of `site` and `kind`, taken if new (the last row when all are).
fn row(site: Site, kind: Kind) -> usize {
    // A location is aligned to 8 bytes: its low three bits are free.
    let key = std::ptr::from_ref(site) as usize | kind as usize;
    for (i, slot) in SITE_KEY[..SITES - 1].iter().enumerate() {
        match slot.compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return i,
            Err(held) if held == key => return i,
            Err(_) => {}
        }
    }
    SITES - 1
}

/// One row of [`sites`]: the site and kind (`None`: the overflow row), the
/// bytes and objects.
pub(crate) type SiteRow = (Option<(Site, Kind)>, i64, i64);

/// Sites holding PC memory now, most bytes first.
pub(crate) fn sites() -> Vec<SiteRow> {
    let mut out: Vec<SiteRow> = (0..SITES)
        .filter_map(|i| {
            let count = SITE_COUNT[i].load(Ordering::Relaxed);
            if count == 0 {
                return None;
            }
            let key = if i == SITES - 1 { 0 } else { SITE_KEY[i].load(Ordering::Acquire) };
            // SAFETY: a key's address is that of a `'static` location ([`row`]).
            let site = (key != 0).then(|| (unsafe { &*((key & !7) as *const Location<'static>) }, ALL[(key & 7).min(KINDS)]));
            Some((site, SITE_BYTES[i].load(Ordering::Relaxed), count))
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.1));
    out
}

/// The kind of memory a heap of `props` is.
pub(crate) fn kind_of(props: &D3D12_HEAP_PROPERTIES) -> Option<Kind> {
    match props.Type {
        D3D12_HEAP_TYPE_UPLOAD => Some(Kind::Upload),
        D3D12_HEAP_TYPE_READBACK => Some(Kind::Readback),
        D3D12_HEAP_TYPE_CUSTOM if props.MemoryPoolPreference == D3D12_MEMORY_POOL_L0 => Some(Kind::CustomL0),
        D3D12_HEAP_TYPE_CUSTOM | D3D12_HEAP_TYPE_DEFAULT | D3D12_HEAP_TYPE_GPU_UPLOAD => Some(Kind::Card),
        _ => Some(Kind::Other),
    }
}

/// Counts `made`, a committed resource, under the caller's line if it is in
/// the card's own memory. Only for committed resources: a placed one
/// answers with its heap's properties too, and its heap is counted
/// ([`heap`]). PC memory is counted where it is made, under the line that
/// asked for it ([`committed`]), so it is not counted again here.
#[track_caller]
pub(crate) fn made(made: &ID3D12Resource) {
    let site = Location::caller();
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a plain query of a live resource; a reserved one answers with
    // an error (it has no heap).
    if unsafe { made.GetHeapProperties(Some(&mut props), None) }.is_ok() && kind_of(&props) == Some(Kind::Card) {
        committed(&props, made, site);
    }
}

/// Counts `made`, a committed resource on `props`, while it lives, under
/// `site`.
pub(crate) fn committed(props: &D3D12_HEAP_PROPERTIES, made: &ID3D12Resource, site: Site) {
    let Some(kind) = kind_of(props) else { return };
    // SAFETY: plain queries of a live resource.
    let bytes = unsafe {
        let desc = made.GetDesc();
        if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            // Committed buffers take whole 64 KiB pages.
            desc.Width.next_multiple_of(1 << 16)
        } else {
            let mut device: Option<ID3D12Device> = None;
            if made.GetDevice(&mut device).is_err() {
                return;
            }
            let Some(device) = device else { return };
            device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes
        }
    };
    watch(made, kind, bytes, site);
}

/// Counts `made`, a heap we made, while it lives.
pub(crate) fn heap(made: &ID3D12Heap, site: Site) {
    // SAFETY: a plain query of a live heap.
    let desc = unsafe { made.GetDesc() };
    if let Some(kind) = kind_of(&desc.Properties) {
        watch(made, kind, desc.SizeInBytes, site);
    }
}

/// Counts `opened`, title memory opened for the card, while it lives.
pub(crate) fn title(opened: &ID3D12Heap, site: Site) {
    // SAFETY: a plain query of a live heap.
    watch(opened, Kind::Title, unsafe { opened.GetDesc() }.SizeInBytes, site);
}

#[repr(C)]
struct Tally {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    kind: Kind,
    bytes: i64,
    row: usize,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static TALLY: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Tally>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Tally>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Tally>());
            add(gone.kind, -gone.bytes, gone.row);
        }
        left
    }
}

/// Adds `bytes` under `kind` and `site` and takes them away when `object`
/// goes. Counted twice, an object keeps the newer count (the older tally is
/// released).
fn watch(object: &ID3D12Object, kind: Kind, bytes: u64, site: Site) {
    const KEY: GUID = GUID::from_u128(0x9b3e6c21_4f7a_4d0e_b5c2_1e8a7f3d6091);
    // At least one byte: the count of objects follows the sign.
    let bytes = (bytes as i64).max(1);
    let row = row(site, kind);
    add(kind, bytes, row);
    let tally = Box::into_raw(Box::new(Tally { methods: &TALLY.0, references: AtomicU32::new(1), kind, bytes, row }));
    // SAFETY: a COM object of ours with one reference, which this drops; the
    // object takes its own. If it is refused, the drop takes the bytes away.
    unsafe {
        let tally = IUnknown::from_raw(tally.cast());
        let _ = object.SetPrivateDataInterface(&KEY, &tally);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_heap() {
        let props = |t, pool| D3D12_HEAP_PROPERTIES { Type: t, MemoryPoolPreference: pool, ..Default::default() };
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_UNKNOWN)), Some(Kind::Upload));
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_READBACK, D3D12_MEMORY_POOL_UNKNOWN)), Some(Kind::Readback));
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0)), Some(Kind::CustomL0));
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L1)), Some(Kind::Card));
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_UNKNOWN)), Some(Kind::Card));
    }

    #[test]
    fn a_tally_takes_its_bytes_back_when_released() {
        // Other-kind: nothing else makes it, so the total is ours alone.
        let before = totals()[Kind::Other as usize];
        let here: Site = Location::caller();
        let at = row(here, Kind::Other);
        assert_eq!(row(here, Kind::Other), at, "a site and kind keep their row");
        assert_ne!(row(here, Kind::Upload), at, "another kind at the same site has its own");
        add(Kind::Other, 3 << 20, at);
        let tally = Box::into_raw(Box::new(Tally {
            methods: &TALLY.0,
            references: AtomicU32::new(1),
            kind: Kind::Other,
            bytes: 3 << 20,
            row: at,
        }));
        let held = || sites().into_iter().find(|r| r.0 == Some((here, Kind::Other))).map(|r| (r.1, r.2));
        // SAFETY: our object with one reference; the clone adds one, both drops release.
        unsafe {
            let first = IUnknown::from_raw(tally.cast());
            let second = first.clone();
            drop(first);
            assert_eq!(totals()[Kind::Other as usize] - before, 3 << 20);
            assert_eq!(held(), Some((3 << 20, 1)));
            drop(second);
        }
        assert_eq!(totals()[Kind::Other as usize], before);
        assert_eq!(held(), None, "a site that holds nothing is not listed");
    }
}
