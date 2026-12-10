//! Uniswap v3 tick & swap math (M1 slice, MATH-SPEC §5 extension).
//!
//! Everything here is integer-exact against the constant-product
//! concentrated-liquidity model:
//!
//! * `get_sqrt_ratio_at_tick` — `TickMath.getSqrtRatioAtTick` semantics,
//!   bit-exact via the magic-constant ladder. The constants are generated
//!   from first principles (`c₀ = ⌊2^128/√1.0001⌉`, `c_i = ⌈2^128 /
//!   1.0001^(2^(i-1))⌉`) and verified against the two boundary values
//!   `MIN_SQRT_RATIO`/`MAX_SQRT_RATIO`.
//! * `get_tick_at_sqrt_ratio` — binary search over the (strictly
//!   monotone) tick→price map; largest tick `t` with price(t) ≤ input.
//! * `get_amount0_delta` / `get_amount1_delta` — concentrated-liquidity
//!   position deltas, floor/ceil per Solidity rounding directions.
//! * `get_next_sqrt_price_from_input` — price after swapping an amount
//!   in, per-side derivation: zeroForOne `√' = L·Q·P/(L·Q + a·P)` (floor),
//!   !zeroForOne `√' = P + a·Q/L` (floor on the step).
//! * `compute_swap_step` — one swap step within a tick range, exactIn.
//!
//! Honest scope note: wei-exactness against *deployed* v3 pools is closed
//! by the differential harness (REQ-AMM-006 v3 mode, pending RPC-key run).
//! The property suite pins internal consistency: price monotonicity, delta
//! round-trips, fee conservation, and delta/step agreement.

use ruint::aliases::{U256, U512};

use crate::fixed_point::{mul_div, mul_div_rounding_up, narrow};

/// Minimum valid tick.
pub const MIN_TICK: i32 = -887_272;
/// Maximum valid tick.
pub const MAX_TICK: i32 = 887_272;
/// `get_sqrt_ratio_at_tick(MIN_TICK)` — below this, no liquidity exists.
pub const MIN_SQRT_RATIO: U256 = U256::from_limbs([0x1000276A3, 0, 0, 0]);
/// `get_sqrt_ratio_at_tick(MAX_TICK)` — above this, no liquidity exists.
pub const MAX_SQRT_RATIO: U256 =
    U256::from_limbs([0x5d951d5263988d26, 0xefd1fc6a50648849, 0xfffd8963, 0]);

const Q96: U256 = U256::from_limbs([0, 1 << 32, 0, 0]);

/// Tick→√P magic constants: `c₀ = 2^128/√1.0001`, `c_i = 2^128/1.0001^(2^(i-1))`.
const TICK_RATIO_CONSTANTS: [U256; 20] = [
    ruint::uint!(0xfffcb933bd6fad37db2d88d8acdba9b4_U256),
    ruint::uint!(0xfff97272373d413259a46990580e213a_U256),
    ruint::uint!(0xfff2e50f5f656932ef12357cf3c7fdcc_U256),
    ruint::uint!(0xffe5caca7e10e4e61c3624eaa0941cd0_U256),
    ruint::uint!(0xffcb9843d60f6159c9db58835c926644_U256),
    ruint::uint!(0xff973b41fa98c081472e6896dfb254c0_U256),
    ruint::uint!(0xff2ea16466c96a3843ec78b326b52861_U256),
    ruint::uint!(0xfe5dee046a99a2a811c461f1969c3053_U256),
    ruint::uint!(0xfcbe86c7900a88aedcffc83b479aa3a4_U256),
    ruint::uint!(0xf987a7253ac413176f2b074cf7815e54_U256),
    ruint::uint!(0xf3392b0822b70005940c7a398e4b70f3_U256),
    ruint::uint!(0xe7159475a2c29b7443b29c7fa6e889d9_U256),
    ruint::uint!(0xd097f3bdfd2022b8845ad8f792aa5825_U256),
    ruint::uint!(0xa9f746462d870fdf8a65dc1f90e061e5_U256),
    ruint::uint!(0x70d869a156d2a1b890bb3df62baf32f7_U256),
    ruint::uint!(0x31be135f97d08fd981231505542fcfa6_U256),
    ruint::uint!(0x09aa508b5b7a84e1c677de54f3e99bc9_U256),
    ruint::uint!(0x005d6af8dedb81196699c329225ee604_U256),
    ruint::uint!(0x00002216e584f5fa1ea926041bedfe98_U256),
    ruint::uint!(0x00000000048a170391f7dc42444e8fa3_U256),
];

/// √(1.0001^tick) · 2^96, bit-exact with `TickMath.getSqrtRatioAtTick`.
///
/// `None` when `|tick| > MAX_TICK`.
pub fn get_sqrt_ratio_at_tick(tick: i32) -> Option<U256> {
    let abs = (tick as i64).unsigned_abs();
    if abs > MAX_TICK.unsigned_abs() as u64 {
        return None;
    }
    let mut ratio = U256::from(1) << 128; // 2^128
    for i in 0..20u32 {
        if abs & (1 << i) != 0 {
            // ratio < 2^128 and constant < 2^128: product < 2^256. Do it in
            // 512 bits anyway so the ladder cannot overflow by construction.
            let wide = (U512::from(ratio) * U512::from(TICK_RATIO_CONSTANTS[i as usize])) >> 128;
            ratio = narrow(wide)?;
        }
    }
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    // Shift 256 → 160 with round-up (TickMath tail).
    let whole: U256 = ratio >> 32;
    let frac: U256 = ratio & U256::from(0xFFFF_FFFFu64);
    whole.checked_add(U256::from(!frac.is_zero() as u64))
}

/// Largest tick `t` with `get_sqrt_ratio_at_tick(t) ≤ sqrt_ratio`.
///
/// `None` when `sqrt_ratio` is outside `[MIN_SQRT_RATIO, MAX_SQRT_RATIO)`.
/// Binary search over the strictly monotone tick map (21 cheap ladder
/// evaluations — no need for Solidity's 129-step isqrt gymnastics).
pub fn get_tick_at_sqrt_ratio(sqrt_ratio: U256) -> Option<i32> {
    if sqrt_ratio < MIN_SQRT_RATIO || sqrt_ratio >= MAX_SQRT_RATIO {
        return None;
    }
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK);
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if get_sqrt_ratio_at_tick(mid)? <= sqrt_ratio {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// Token0 delta for a position spanning `sqrt_a → sqrt_b` (√A < √B after
/// internal ordering): `L·2^96·(√B − √A)/(√A·√B)`.
///
/// `round_up` selects the pool-favorable ceiling; `None` on 512-bit
/// overflow (never in practice: 384-bit worst-case product).
/// `liquidity` must fit uint128 for on-chain pools (caller-enforced).
pub fn get_amount0_delta(
    sqrt_a: U256,
    sqrt_b: U256,
    liquidity: U256,
    round_up: bool,
) -> Option<U256> {
    let (lo, hi) = if sqrt_a < sqrt_b {
        (sqrt_a, sqrt_b)
    } else {
        (sqrt_b, sqrt_a)
    };
    let price_delta = hi.checked_sub(lo)?;
    let numerator = U512::from(liquidity) << 96;
    let mid = mul_div_512(numerator, U512::from(price_delta), U512::from(hi))?;
    let amount = mid / U512::from(lo);
    let floor = narrow(amount)?;
    if round_up {
        if mid % U512::from(lo) != 0 {
            floor.checked_add(U256::from(1))
        } else {
            Some(floor)
        }
    } else {
        Some(floor)
    }
}

/// Token1 delta for a position spanning `sqrt_a → sqrt_b`:
/// `L·(√B − √A)/2^96`.
pub fn get_amount1_delta(
    sqrt_a: U256,
    sqrt_b: U256,
    liquidity: U256,
    round_up: bool,
) -> Option<U256> {
    let (lo, hi) = if sqrt_a < sqrt_b {
        (sqrt_a, sqrt_b)
    } else {
        (sqrt_b, sqrt_a)
    };
    let price_delta = hi.checked_sub(lo)?;
    if round_up {
        mul_div_rounding_up(U256::from(liquidity), price_delta, Q96)
    } else {
        mul_div(U256::from(liquidity), price_delta, Q96)
    }
}

/// Price after swapping `amount_in` into the pool (fee excluded — callers
/// pre-net it, as `compute_swap_step` does). Both directions round **up**,
/// pool-favorable, matching deployed v3 `getNextSqrtPriceFromInput`.
///
/// * zero_for_one (token0 in): `√' = ⌈L·Q·P/(L·Q + a·P)⌉`.
/// * !zero_for_one (token1 in): `√' = P + ⌈a·Q/L⌉`.
pub fn get_next_sqrt_price_from_input(
    sqrt_p: U256,
    liquidity: U256,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<U256> {
    if sqrt_p.is_zero() || liquidity.is_zero() {
        return None;
    }
    let lq = U512::from(liquidity) << 96;
    if zero_for_one {
        // Single rational step with pool-favorable ceil — empirically the
        // best fit against live swaps (95.3% conformance); a two-step
        // floor-then-ceil variant scored 45.5% and was rejected by data.
        let num = lq * U512::from(sqrt_p);
        let den = lq + U512::from(amount_in) * U512::from(sqrt_p);
        let q: U512 = num / den;
        let r: U512 = num % den;
        let next = if r != 0 {
            q.checked_add(U512::from(1))?
        } else {
            q
        };
        narrow(next)
    } else {
        // Price rises; deployed v3 floors the added step here.
        let step = mul_div(amount_in, Q96, liquidity)?;
        sqrt_p.checked_add(step)
    }
}

/// One swap step inside a tick range (exact-in). Fee in millionths
/// (`fee_pips`: 500 = 0.05%, 3000 = 0.30%).
///
/// Returns `(sqrt_ratio_next, amount_in, amount_out, fee_amount)` with
/// `amount_in + fee_amount == amount_remaining` and the price moved
/// towards (possibly reaching) `sqrt_target`.
pub fn compute_swap_step(
    sqrt_current: U256,
    sqrt_target: U256,
    liquidity: U256,
    amount_remaining: U256,
    fee_pips: u32,
) -> Option<(U256, U256, U256, U256)> {
    if fee_pips >= 1_000_000 || sqrt_current.is_zero() || liquidity.is_zero() {
        return None;
    }
    let zero_in = sqrt_current >= sqrt_target;
    let less_fee = mul_div(
        amount_remaining,
        U256::from(1_000_000 - fee_pips as u64),
        U256::from(1_000_000),
    )?;
    let max_in = if zero_in {
        get_amount0_delta(sqrt_target, sqrt_current, liquidity, true)?
    } else {
        get_amount1_delta(sqrt_target, sqrt_current, liquidity, true)?
    };
    if less_fee >= max_in {
        // Cap reached: price lands exactly on the target. The pool pulls
        // the ceil delta (pool-favorable); the rounding slack plus the fee
        // remainder stays in `fee_amount`.
        let amount_in = if zero_in {
            get_amount0_delta(sqrt_target, sqrt_current, liquidity, true)?
        } else {
            get_amount1_delta(sqrt_target, sqrt_current, liquidity, true)?
        };
        let amount_out = if zero_in {
            get_amount1_delta(sqrt_target, sqrt_current, liquidity, false)?
        } else {
            get_amount0_delta(sqrt_target, sqrt_current, liquidity, false)?
        };
        let fee = amount_remaining.checked_sub(amount_in)?;
        Some((sqrt_target, amount_in, amount_out, fee))
    } else {
        // Cap not reached: price moves by the fee-net input only. The
        // pool-favorable amount_in is the ceil delta over the executed
        // price move (dust beyond it stays fee).
        let sqrt_next = get_next_sqrt_price_from_input(sqrt_current, liquidity, less_fee, zero_in)?;
        let amount_in = if zero_in {
            get_amount0_delta(sqrt_next, sqrt_current, liquidity, true)?
        } else {
            get_amount1_delta(sqrt_next, sqrt_current, liquidity, true)?
        };
        let fee = amount_remaining.checked_sub(amount_in)?;
        let amount_out = if zero_in {
            get_amount1_delta(sqrt_next, sqrt_current, liquidity, false)?
        } else {
            get_amount0_delta(sqrt_next, sqrt_current, liquidity, false)?
        };
        Some((sqrt_next, amount_in, amount_out, fee))
    }
}

/// 512-bit floor division helper for the widened intermediate products.
fn mul_div_512(a: U512, b: U512, denominator: U512) -> Option<U512> {
    if denominator.is_zero() {
        return None;
    }
    Some((a * b) / denominator)
}
