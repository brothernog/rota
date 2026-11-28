//! Small buffers cut from blocks instead of an allocation each
//! (`VICTORY_BUFFER_BLOCKS=1`; off by default).
//!
//! When a cutscene began, one five-second frame made some 3,400 host copies
//! of title buffers in the card's memory (155 KB each on average) and 8,600
//! allocations in all: each its own committed buffer, made resident
//! (`MakeResident`, 3.9 s summed over the burst, up to 729 ms one call once
//! the card was near its budget) and waited for until mapped (867 ms). Here
//! a buffer of up to [`SMALL`] bytes is placed in a block of [`BLOCK`]
//! bytes, and only the block is made resident and waited for.
//!
//! Pieces are cut front to back and never cut again: a block's memory is
//! zeros when it is made, as a committed buffer's is, and a piece given
//! back may still hold bytes a later copy must not show. A block goes when
//! its last piece does (the newest stays for the next ones), so the memory
//! of a piece given back stays until the others of its block go too.
//! shortcut: no piece is reused, so a block a long-lived piece holds keeps
//! its other pieces' memory; reuse wants the card's side cleared.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block.
const BLOCK: u64 = 16 << 20;
/// The largest buffer cut from one.
pub(crate) const SMALL: u64 = 1 << 20;
/// Where pieces start: committed buffers take whole 64 KiB pages too.
const STEP: u64 = 64 << 10;

/// Whether small buffers are cut from blocks.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BUFFER_BLOCKS").is_some_and(|v| v == "1"))
}

/// Which memory a block is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Side {
    /// The PC's, mapped by the CPU (write-back), as `Host::shared_buffer`.
    Pc,
    /// The card's own, as `Host::uav_buffer`.
    Card,
}

/// Front-to-back cutting of blocks, apart from the memory itself (`M`).
struct Cuts<M> {
    /// `None`: a block that went, its place to be used again.
    blocks: Vec<Option<Cut<M>>>,
    /// The block pieces are cut from now.
    newest: Option<usize>,
    /// Numbers blocks, so that a piece given back finds its own.
    made: u64,
}

struct Cut<M> {
    memory: M,
    id: u64,
    /// Where the next piece starts.
    next: u64,
    /// Pieces not given back.
    live: u64,
}

impl<M> Cuts<M> {
    const fn new() -> Self {
        Cuts { blocks: Vec::new(), newest: None, made: 0 }
    }

    /// A place for `len` bytes: the block's index and number, its memory,
    /// and where in it; `make` makes a block when the newest has no room.
    fn take(&mut self, len: u64, make: impl FnOnce() -> Option<M>) -> Option<(u64, &M, u64)> {
        let step = len.next_multiple_of(STEP);
        if step > BLOCK {
            return None;
        }
        let room = self.newest.and_then(|i| self.blocks[i].as_ref()).is_some_and(|b| b.next + step <= BLOCK);
        if !room {
            let memory = make()?;
            self.made += 1;
            let block = Cut { memory, id: self.made, next: 0, live: 0 };
            // The block pieces were cut from before goes once it holds none.
            let old = self.newest.take();
            if let Some(i) = old
                && self.blocks[i].as_ref().is_some_and(|b| b.live == 0)
            {
                self.blocks[i] = None;
            }
            let i = match self.blocks.iter().position(Option::is_none) {
                Some(i) => i,
                None => {
                    self.blocks.push(None);
                    self.blocks.len() - 1
                }
            };
            self.blocks[i] = Some(block);
            self.newest = Some(i);
        }
        let block = self.blocks[self.newest?].as_mut()?;
        let at = block.next;
        block.next += step;
        block.live += 1;
        Some((block.id, &block.memory, at))
    }

    /// A piece of block `id` was given back: the block, if it goes now.
    fn give(&mut self, id: u64) -> Option<M> {
        let i = self.blocks.iter().position(|b| b.as_ref().is_some_and(|b| b.id == id))?;
        let block = self.blocks[i].as_mut()?;
        block.live -= 1;
        if block.live > 0 || self.newest == Some(i) {
            return None;
        }
        self.blocks[i].take().map(|b| b.memory)
    }

    fn count(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

struct Heap(ID3D12Heap);
// SAFETY: a D3D12 object (free-threaded).
unsafe impl Send for Heap {}

static PC: Mutex<Cuts<Heap>> = Mutex::new(Cuts::new());
static CARD: Mutex<Cuts<Heap>> = Mutex::new(Cuts::new());

fn cuts(side: Side) -> std::sync::MutexGuard<'static, Cuts<Heap>> {
    match side {
        Side::Pc => &PC,
        Side::Card => &CARD,
    }
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// Blocks alive now, of the PC's memory and of the card's.
pub(crate) fn blocks() -> [usize; 2] {
    [cuts(Side::Pc).count(), cuts(Side::Card).count()]
}

/// A new block, resident and mapped for the card.
fn block(device: &ID3D12Device, side: Side) -> Option<Heap> {
    let properties = match side {
        Side::Pc => D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        Side::Card => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
    };
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: properties,
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        crate::residency::allocation_error(&e);
        tracing::warn!(error = %e, ?side, "no block for small buffers");
        return None;
    }
    let heap = heap?;
    if let Err(e) = crate::host::resident(device, &heap).and_then(|()| crate::host::mapped(device)) {
        tracing::warn!(error = %e, ?side, "a block for small buffers is not resident");
        return None;
    }
    crate::pcmem::heap(&heap, std::panic::Location::caller());
    Some(Heap(heap))
}

/// A buffer of `size` bytes (at most [`SMALL`]) that shaders may write, in
/// the common state, cut from a block of `side`; `None`: not cut (off, too
/// big, or the host refused), and the caller makes one of its own.
pub(crate) fn cut(device: &ID3D12Device, side: Side, size: u64) -> Option<ID3D12Resource> {
    if !on() || size > SMALL {
        return None;
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    let id = {
        let mut cuts = cuts(side);
        let (id, heap, at) = cuts.take(size.max(1), || block(device, side))?;
        // SAFETY: the place is no one else's; the block lives while a piece
        // of it does.
        if let Err(e) = unsafe { device.CreatePlacedResource(&heap.0, at, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) } {
            tracing::warn!(error = %e, ?side, size, "no buffer cut from a block");
        }
        if made.is_none() {
            // Never handed out: given back at once.
            drop(cuts.give(id));
            return None;
        }
        id
    };
    let made = made?;
    give_back_with(&made, side, id);
    Some(made)
}

#[repr(C)]
struct Piece {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    side: Side,
    block: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static PIECE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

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
    unsafe { (*this.cast::<Piece>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Piece>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Piece>());
            // The block, if it goes, is freed outside the lock.
            let block = cuts(gone.side).give(gone.block);
            drop(block);
        }
        left
    }
}

/// Makes `buffer` give its piece of block `block` back when its last
/// reference goes (as a committed buffer would go then).
fn give_back_with(buffer: &ID3D12Resource, side: Side, block: u64) {
    const KEY: GUID = GUID::from_u128(0x41d7b3e2_8c05_4f9a_a6e1_3b0c9d27f584);
    let piece = Box::into_raw(Box::new(Piece { methods: &PIECE.0, references: AtomicU32::new(1), side, block }));
    // SAFETY: a COM object of ours with one reference, which this drops; the
    // buffer takes its own.
    unsafe {
        let piece = IUnknown::from_raw(piece.cast());
        if buffer.SetPrivateDataInterface(&KEY, &piece).is_err() {
            // Kept for good: the block is never freed under the buffer.
            std::mem::forget(piece);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_go_front_to_back_and_a_block_goes_with_its_last_piece() {
        let mut cuts: Cuts<u32> = Cuts::new();
        let made = std::cell::Cell::new(0u32);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (a, _, at_a) = cuts.take(4, make).unwrap();
        let (b, _, at_b) = cuts.take(STEP + 1, make).unwrap();
        assert_eq!((a, b, at_a, at_b), (1, 1, 0, STEP), "small pieces start on 64 KiB steps");
        assert!(cuts.take(BLOCK + 1, make).is_none(), "more than a block: not cut");
        // A piece given back is not cut again: the next one goes after it.
        assert_eq!(cuts.give(a), None, "the newest block stays");
        let (_, _, at_c) = cuts.take(4, make).unwrap();
        assert_eq!(at_c, 3 * STEP);
        // The rest of the block: then a new one.
        let (_, _, at_d) = cuts.take(BLOCK - 4 * STEP, make).unwrap();
        assert_eq!(at_d, 4 * STEP);
        let (e, memory, at_e) = cuts.take(4, make).map(|(e, m, at)| (e, *m, at)).unwrap();
        assert_eq!((e, memory, at_e, cuts.count()), (2, 2, 0, 2));
        // The old block goes with its last piece.
        assert_eq!(cuts.give(b), None);
        assert_eq!(cuts.give(1), None);
        assert_eq!(cuts.give(1), Some(1));
        assert_eq!(cuts.count(), 1);
    }

    #[test]
    fn an_empty_block_goes_when_a_newer_one_is_made() {
        let mut cuts: Cuts<u32> = Cuts::new();
        let (a, ..) = cuts.take(BLOCK, || Some(7)).unwrap();
        assert_eq!(cuts.give(a), None, "the newest stays");
        let (b, memory) = cuts.take(4, || Some(8)).map(|(b, m, _)| (b, *m)).unwrap();
        assert_eq!((b, memory, cuts.count()), (2, 8, 1), "the empty one went");
    }
}
