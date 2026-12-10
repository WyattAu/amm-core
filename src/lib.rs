//! Bit-exact AMM invariant math for EVM DEXs.
//!
//! Spec: `docs/MATH-SPEC.md` (REQ-AMM-###). Theorems justifying the
//! optimization model are machine-checked in `proofs/` (THM-1..6).
//!
//! Two models live here:
//!
//! * **Integer model** (`fixed_point`, `v2`) — bit-exact with on-chain
//!   arithmetic. No floating point in this crate (REQ-AMM-001).
//! * **Real model** — lives in the Lean proofs; used to justify solver
//!   claims (strict concavity ⇒ unique optimal input size).
//!
//! The binding contract between the models is differential testing against
//! real chain history (REQ-AMM-006, `tests/differential.rs`).

pub mod fixed_point;
pub mod v2;
pub mod v3;

pub use fixed_point::{mul_div, mul_div_rounding_up, narrow, widen};
pub use ruint::aliases::U256;
pub use v2::{
    get_amount_in_with_fee, get_amount_out, get_amount_out_with_fee, V2_FEE_DENOMINATOR,
    V2_FEE_NUMERATOR,
};
pub use v3::{
    compute_swap_step, get_amount0_delta, get_amount1_delta, get_next_sqrt_price_from_input,
    get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio, MAX_SQRT_RATIO, MAX_TICK, MIN_SQRT_RATIO,
    MIN_TICK,
};
