//! What of ours lies in PC memory the card reads (the census).
//!
//! The system tells only a total for the card's PC-memory segment
//! (`QueryVideoMemoryInfo`, non-local). Here every heap and committed
//! resource we make in PC memory adds its bytes under its kind when made
//! ([`committed`], [`title`]) and takes them away when its last
//! reference goes: a small COM object rides on it as private data, and the
//! object's release is the resource's. Resources placed in a heap are not
//! counted (every heap we make for them is in card memory). What the system counts and we do not is what the
//! overlay shows as unaccounted (driver spill, the runtime's own memory).
//!
//! Atomics only: a few adds per creation, nothing per frame.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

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
}

/// The number of kinds; the overlay's columns follow [`Kind`]'s order.
pub(crate) const KINDS: usize = 5;

static BYTES: [AtomicI64; KINDS] = [const { AtomicI64::new(0) }; KINDS];

fn add(kind: Kind, bytes: i64) {
    BYTES[kind as usize].fetch_add(bytes, Ordering::Relaxed);
}

/// Bytes held now, by kind.
pub(crate) fn totals() -> [i64; KINDS] {
    BYTES.each_ref().map(|b| b.load(Ordering::Relaxed))
}

/// The kind of PC memory a heap of `props` is; `None`: card memory.
pub(crate) fn kind_of(props: &D3D12_HEAP_PROPERTIES) -> Option<Kind> {
    match props.Type {
        D3D12_HEAP_TYPE_UPLOAD => Some(Kind::Upload),
        D3D12_HEAP_TYPE_READBACK => Some(Kind::Readback),
        D3D12_HEAP_TYPE_CUSTOM if props.MemoryPoolPreference == D3D12_MEMORY_POOL_L0 => Some(Kind::CustomL0),
        D3D12_HEAP_TYPE_CUSTOM | D3D12_HEAP_TYPE_DEFAULT | D3D12_HEAP_TYPE_GPU_UPLOAD => None,
        _ => Some(Kind::Other),
    }
}

/// Counts `made`, a committed resource on `props`, while it lives.
pub(crate) fn committed(props: &D3D12_HEAP_PROPERTIES, made: &ID3D12Resource) {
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
    watch(made, kind, bytes);
}

/// Counts `opened`, title memory opened for the card, while it lives.
pub(crate) fn title(opened: &ID3D12Heap) {
    // SAFETY: a plain query of a live heap.
    watch(opened, Kind::Title, unsafe { opened.GetDesc() }.SizeInBytes);
}

#[repr(C)]
struct Tally {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    kind: Kind,
    bytes: i64,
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
            add(gone.kind, -gone.bytes);
        }
        left
    }
}

/// Adds `bytes` under `kind` and takes them away when `object` goes. Counted
/// twice, an object keeps the newer count (the older tally is released).
fn watch(object: &ID3D12Object, kind: Kind, bytes: u64) {
    const KEY: GUID = GUID::from_u128(0x9b3e6c21_4f7a_4d0e_b5c2_1e8a7f3d6091);
    let bytes = bytes as i64;
    add(kind, bytes);
    let tally = Box::into_raw(Box::new(Tally { methods: &TALLY.0, references: AtomicU32::new(1), kind, bytes }));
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
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L1)), None);
        assert_eq!(kind_of(&props(D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_UNKNOWN)), None);
    }

    #[test]
    fn a_tally_takes_its_bytes_back_when_released() {
        // Other-kind: nothing else makes it, so the total is ours alone.
        let before = totals()[Kind::Other as usize];
        add(Kind::Other, 3 << 20);
        let tally = Box::into_raw(Box::new(Tally {
            methods: &TALLY.0,
            references: AtomicU32::new(1),
            kind: Kind::Other,
            bytes: 3 << 20,
        }));
        // SAFETY: our object with one reference; the clone adds one, both drops release.
        unsafe {
            let first = IUnknown::from_raw(tally.cast());
            let second = first.clone();
            drop(first);
            assert_eq!(totals()[Kind::Other as usize] - before, 3 << 20);
            drop(second);
        }
        assert_eq!(totals()[Kind::Other as usize], before);
    }
}
