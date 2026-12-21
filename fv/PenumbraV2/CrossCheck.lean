import PenumbraV2.Field
import PenumbraV2.Gadgets
import PenumbraV2.PoolTurnstile

namespace PenumbraV2.CrossCheck

/-- Deployed `tx_circuit.rs` & `replicated.rs` protocol constants. -/
def TREE_DEPTH : Nat := 24
def SUM_BITS : Nat := 72
def MAX_BLOCK_PQ_TXS : Nat := 64
def MAX_BLOCK_PQ_BYTES : Nat := 8 * 1024 * 1024

/-- Maximum number of 64-bit items sum-safe in `SUM_BITS = 72` without overflow (`255`). -/
theorem sum_bits_no_overflow_255_items : 255 * (2 ^ 64 - 1) < 2 ^ SUM_BITS := by
  decide

/-- Concrete check: `TREE_DEPTH = 24` holds `16,777,216` leaves. -/
theorem tree_depth_24_leaves : 2 ^ TREE_DEPTH = 16777216 := by
  decide

/-- Concrete check: `MAX_BLOCK_PQ_BYTES = 8 MiB`. -/
theorem max_block_pq_bytes_8mib : MAX_BLOCK_PQ_BYTES = 8388608 := by
  decide

/-- Concrete check: `PQ_MIGRATION_CHANNEL = u64::MAX`. -/
theorem pq_migration_channel_is_u64_max : PQ_MIGRATION_CHANNEL = 2 ^ 64 - 1 := by
  decide

/-- Concrete domain tags pinned verbatim from `crates/pq/pq-pool/src/tx_circuit.rs`. -/
def D_ASK : Nat := 0x7032_6173_6b00_0000_0000_0000_0000_0001
def D_NK : Nat := 0x7032_6e6b_0000_0000_0000_0000_0000_0002
def D_AK : Nat := 0x7032_616b_0000_0000_0000_0000_0000_0003
def D_IVK : Nat := 0x7032_6976_6b00_0000_0000_0000_0000_0004
def D_PKD : Nat := 0x7032_706b_6400_0000_0000_0000_0000_0005
def D_CM : Nat := 0x7032_636d_0000_0000_0000_0000_0000_0006
def D_NF : Nat := 0x7032_6e66_0000_0000_0000_0000_0000_0007
def D_EMPTY : Nat := 0x7032_656d_7074_7900_0000_0000_0000_0008
def D_VOTE : Nat := 0x7032_766f_7465_0000_0000_0000_0000_0009

/-- All 9 domain tags are pairwise distinct. -/
theorem domain_tags_pairwise_distinct :
    [D_ASK, D_NK, D_AK, D_IVK, D_PKD, D_CM, D_NF, D_EMPTY, D_VOTE].Nodup := by
  decide

/-- Concrete `GF(2^128)` bit-packing check matching `gadgets::alloc_bits`. -/
theorem gf128_pack_bits_13 :
    GF128.packBits [true, false, true, true] = 13#128 := by
  decide

set_option maxRecDepth 2000 in
/-- Concrete `GF(2^128)` carryless multiplication smoke check: `x^127 * x = 0x87`. -/
theorem gf128_mul_irreducible_poly :
    GF128.mul (GF128.basis 127) (GF128.basis 1) = 0x87#128 := by
  decide

/-- Concrete `addBitsSpec` check: `15 + 1 = 16` with carry out (`[false, false, false, false]`, `true`). -/
theorem add_bits_4bit_overflow_carry :
    addBitsSpec false [true, true, true, true] [true, false, false, false] =
      ([false, false, false, false], true) := by
  decide

/-- Concrete char-2 attack demonstration: `[1, 1, 1]` has `bits = 3` yet XORs to `1`. -/
theorem char2_111_xors_to_one :
    GF128.add GF128.one (GF128.add GF128.one GF128.one) = GF128.one := by
  decide

end PenumbraV2.CrossCheck
