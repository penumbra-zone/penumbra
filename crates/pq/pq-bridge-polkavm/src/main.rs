//! `#![no_std]` `#![no_main]` PolkaVM (`pallet-revive`) contract wrapping
//! `penumbra-pq-bridge-contract` for Polkadot Asset Hub (`para_id = 1000`, `riscv64`).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::panic::PanicInfo;

use pallet_revive_uapi::{HostFn, HostFnImpl, ReturnFlags, StorageFlags};
use penumbra_pq_bridge_contract::{call_rotate_epoch_bytes, call_settle_packet_bytes};

#[cfg(any(all(any(target_arch = "riscv32", target_arch = "riscv64"), target_feature = "e"), doc))]
polkavm_derive::min_stack_size!(32768);

const ARENA_SIZE: usize = 512 * 1024;
const MAX_CALLDATA_BYTES: usize = 256 * 1024;
const MAX_STATE_BYTES: usize = 64 * 1024;
const STATE_KEY: [u8; 32] = *b"penumbra2-pq-bridge-vault-v1\0\0\0\0";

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
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    unsafe {
        core::arch::asm!("unimp", options(noreturn));
    }
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    loop {}
}

/// Reset the deterministic per-call bump arena before each contract invocation.
#[inline]
fn reset_arena() {
    unsafe {
        *ALLOC.offset.get() = 0;
    }
}

#[inline]
fn revert() -> ! {
    HostFnImpl::return_value(ReturnFlags::REVERT, &[])
}

#[inline]
fn return_ok(data: &[u8]) -> ! {
    HostFnImpl::return_value(ReturnFlags::empty(), data)
}

fn read_calldata() -> Vec<u8> {
    let size = HostFnImpl::call_data_size();
    if size == 0 || size > MAX_CALLDATA_BYTES as u64 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    HostFnImpl::call_data_copy(&mut buf, 0);
    buf
}

fn load_state() -> Vec<u8> {
    let mut backing = vec![0u8; MAX_STATE_BYTES];
    let len = {
        let mut out: &mut [u8] = &mut backing;
        if HostFnImpl::get_storage(StorageFlags::empty(), &STATE_KEY, &mut out).is_err() {
            revert();
        }
        out.len()
    };
    backing.truncate(len);
    backing
}

fn split_state_and_arg(input: &[u8]) -> (&[u8], &[u8]) {
    if input.len() < 4 {
        revert();
    }
    let state_len = u32::from_le_bytes([input[0], input[1], input[2], input[3]]) as usize;
    let rest = &input[4..];
    if state_len > rest.len() {
        revert();
    }
    (&rest[..state_len], &rest[state_len..])
}

fn exec_settle(state_bytes: &[u8], payload: &[u8]) -> ! {
    match call_settle_packet_bytes(state_bytes, payload) {
        Ok((next_state, settled)) => {
            HostFnImpl::set_storage(StorageFlags::empty(), &STATE_KEY, &next_state);
            return_ok(&settled.packet_id);
        }
        Err(_) => revert(),
    }
}

fn exec_rotate(state_bytes: &[u8], rot_bytes: &[u8]) -> ! {
    match call_rotate_epoch_bytes(state_bytes, rot_bytes) {
        Ok((next_state, new_epoch)) => {
            HostFnImpl::set_storage(StorageFlags::empty(), &STATE_KEY, &next_state);
            return_ok(&new_epoch.to_le_bytes());
        }
        Err(_) => revert(),
    }
}

/// Standard `pallet-revive` contract constructor entrypoint.
///
/// Constructor calldata modes:
/// - `0x00 || state_bytes` — persist initial `BridgeVaultState` and return empty.
/// - `0x01 || state_len_u32_le || state_bytes || payload_bytes` — persist, reload, run
///   `settle_packet`, persist updated state, and return 32-byte `packet_id`.
/// - `0x02 || state_len_u32_le || state_bytes || rot_bytes` — persist, reload, run
///   `rotate_epoch`, persist updated state, and return 8-byte LE `new_epoch`.
#[polkavm_derive::polkavm_export]
pub extern "C" fn deploy() {
    reset_arena();
    let input = read_calldata();
    let Some((&mode, body)) = input.split_first() else {
        revert();
    };
    match mode {
        0x00 => {
            if body.is_empty() || body.len() > MAX_STATE_BYTES {
                revert();
            }
            HostFnImpl::set_storage(StorageFlags::empty(), &STATE_KEY, body);
            return_ok(&[]);
        }
        0x01 => {
            let (state_bytes, payload) = split_state_and_arg(body);
            if state_bytes.is_empty() || state_bytes.len() > MAX_STATE_BYTES {
                revert();
            }
            HostFnImpl::set_storage(StorageFlags::empty(), &STATE_KEY, state_bytes);
            let stored = load_state();
            exec_settle(&stored, payload);
        }
        0x02 => {
            let (state_bytes, rot_bytes) = split_state_and_arg(body);
            if state_bytes.is_empty() || state_bytes.len() > MAX_STATE_BYTES {
                revert();
            }
            HostFnImpl::set_storage(StorageFlags::empty(), &STATE_KEY, state_bytes);
            let stored = load_state();
            exec_rotate(&stored, rot_bytes);
        }
        _ => revert(),
    }
}

/// Standard `pallet-revive` contract call entrypoint.
///
/// Selectors:
/// - `0x01 || payload_bytes` — verify Simplex finality + QMDB BLAKE3 MMR packet proof, persist
///   replay set update, and return 32-byte `packet_id`.
/// - `0x02 || rot_bytes` — verify Bonsai-160 quorum epoch rotation, persist new validator set,
///   and return 8-byte LE `new_epoch`.
#[polkavm_derive::polkavm_export]
pub extern "C" fn call() {
    reset_arena();
    let input = read_calldata();
    let Some((&selector, body)) = input.split_first() else {
        revert();
    };
    let state_bytes = load_state();
    match selector {
        0x01 => exec_settle(&state_bytes, body),
        0x02 => exec_rotate(&state_bytes, body),
        _ => revert(),
    }
}
