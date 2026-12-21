//! `#![no_std]` `#![no_main]` PolkaVM (`pallet-revive`) contract wrapper around
//! `penumbra-pq-bridge-contract` for Polkadot Asset Hub (`para_id = 1000`).

#![no_std]
#![no_main]

extern crate alloc;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use core::slice;

use penumbra_pq_bridge_contract::{call_rotate_epoch_bytes, call_settle_packet_bytes};

#[cfg(any(all(any(target_arch = "riscv32", target_arch = "riscv64"), target_feature = "e"), doc))]
polkavm_derive::min_stack_size!(32768);

const ARENA_SIZE: usize = 256 * 1024;

#[repr(align(16))]
struct Arena([u8; ARENA_SIZE]);

struct BumpAlloc {
    arena: UnsafeCell<Arena>,
    offset: UnsafeCell<usize>,
}

// SAFETY: PolkaVM contracts execute strictly single-threaded.
unsafe impl Sync for BumpAlloc {}

unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(1);
        let size = layout.size();
        let cur = unsafe { *self.offset.get() };
        let aligned = (cur + align - 1) & !(align - 1);
        let Some(end) = aligned.checked_add(size) else {
            return core::ptr::null_mut();
        };
        if end > ARENA_SIZE {
            return core::ptr::null_mut();
        }
        unsafe {
            *self.offset.get() = end;
            (*self.arena.get()).0.as_mut_ptr().add(aligned)
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

#[global_allocator]
static ALLOC: BumpAlloc = BumpAlloc {
    arena: UnsafeCell::new(Arena([0u8; ARENA_SIZE])),
    offset: UnsafeCell::new(0),
};

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    #[cfg(target_arch = "riscv32")]
    unsafe {
        core::arch::asm!("unimp", options(noreturn));
    }
    #[cfg(not(target_arch = "riscv32"))]
    loop {}
}

#[inline]
unsafe fn write_out(src: &[u8], out_ptr: u32, out_cap: u32) -> u32 {
    if src.len() > out_cap as usize {
        return u32::MAX;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), out_ptr as *mut u8, src.len());
    }
    src.len() as u32
}

/// Reset the deterministic per-call bump arena before each contract invocation.
#[inline]
fn reset_arena() {
    unsafe {
        *ALLOC.offset.get() = 0;
    }
}

/// Standard `pallet-revive` contract constructor entrypoint.
#[polkavm_derive::polkavm_export]
pub extern "C" fn deploy() -> u32 {
    0
}

/// Standard `pallet-revive` contract call entrypoint.
#[polkavm_derive::polkavm_export]
pub extern "C" fn call() -> u32 {
    0
}

/// Verify a Penumbra v2 Simplex finality + QMDB BLAKE3 MMR packet proof and update vault state.
/// Returns updated state byte length written to `out_ptr`, or `u32::MAX` on rejection.
#[polkavm_derive::polkavm_export]
pub extern "C" fn settle_packet(
    state_ptr: u32,
    state_len: u32,
    payload_ptr: u32,
    payload_len: u32,
    out_ptr: u32,
    out_cap: u32,
) -> u32 {
    reset_arena();
    let state_bytes = unsafe { slice::from_raw_parts(state_ptr as *const u8, state_len as usize) };
    let payload = unsafe { slice::from_raw_parts(payload_ptr as *const u8, payload_len as usize) };
    match call_settle_packet_bytes(state_bytes, payload) {
        Ok((next_state, _settled)) => unsafe { write_out(&next_state, out_ptr, out_cap) },
        Err(_) => u32::MAX,
    }
}

/// Verify a Bonsai-160 threshold-signed epoch validator rotation and update vault state.
/// Returns updated state byte length written to `out_ptr`, or `u32::MAX` on rejection.
#[polkavm_derive::polkavm_export]
pub extern "C" fn rotate_epoch(
    state_ptr: u32,
    state_len: u32,
    rot_ptr: u32,
    rot_len: u32,
    out_ptr: u32,
    out_cap: u32,
) -> u32 {
    reset_arena();
    let state_bytes = unsafe { slice::from_raw_parts(state_ptr as *const u8, state_len as usize) };
    let rot_bytes = unsafe { slice::from_raw_parts(rot_ptr as *const u8, rot_len as usize) };
    match call_rotate_epoch_bytes(state_bytes, rot_bytes) {
        Ok((next_state, _new_epoch)) => unsafe { write_out(&next_state, out_ptr, out_cap) },
        Err(_) => u32::MAX,
    }
}
