//! Property tests for the v3 math slice (M1): TickMath, SqrtPriceMath
//! deltas, and computeSwapStep. These pin *internal consistency* —
//! monotonicity, round-trips, rounding-lattice, fee conservation, and
//! step/delta agreement. Wei-exactness against deployed pools closes via
//! the v3 differential harness (REQ-AMM-006 v3 mode).

use proptest::prelude::*;
use ruint::aliases::U256;

use amm_core::v3::{
    compute_swap_step, get_amount0_delta, get_amount1_delta, get_next_sqrt_price_from_input,
    get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio, MAX_SQRT_RATIO, MAX_TICK, MIN_SQRT_RATIO,
    MIN_TICK,
};

fn arb_tick() -> impl Strategy<Value = i32> {
    MIN_TICK..=MAX_TICK
}

/// Realistic liquidity: up to 2^96 (major pools sit below 2^80-ish).
fn arb_liq() -> impl Strategy<Value = U256> {
    (any::<u64>(), any::<u32>()).prop_map(|(hi, lo)| (U256::from(hi) << 32) | U256::from(lo))
}

fn arb_fee() -> impl Strategy<Value = u32> {
    proptest::sample::select(vec![100u32, 500, 3000, 10_000])
}

proptest! {
    #[test]
    fn tick_price_monotone(t in arb_tick()) {
        let a = get_sqrt_ratio_at_tick(t).unwrap();
        let b = get_sqrt_ratio_at_tick(t + 1).unwrap();
        prop_assert!(a < b);
        if t > MIN_TICK {
            prop_assert!(MIN_SQRT_RATIO < a);
        }
        if t + 1 < MAX_TICK {
            prop_assert!(b < MAX_SQRT_RATIO);
        }
    }

    #[test]
    fn tick_round_trip(t in arb_tick()) {
        let sqrt = get_sqrt_ratio_at_tick(t).unwrap();
        let back = get_tick_at_sqrt_ratio(sqrt).unwrap();
        // getTickAtSqrtRatio returns the largest tick whose price ≤ input;
        // strict monotonicity means the answer is exactly t.
        prop_assert_eq!(back, t);
    }

    #[test]
    fn amount_deltas_positive_and_scaled(t in arb_tick(), liq in arb_liq()) {
        let a = get_sqrt_ratio_at_tick(t).unwrap();
        let b = get_sqrt_ratio_at_tick((t + 60).min(MAX_TICK)).unwrap();
        if a >= b {
            return Ok(());
        }
        let a0 = get_amount0_delta(a, b, liq, false).unwrap();
        let a1 = get_amount1_delta(a, b, liq, false).unwrap();
        prop_assert!(a0 > 0 && a1 > 0);
        // Doubling liquidity doubles deltas up to the floor-division
        // rounding slack (|Δ(2L) − 2Δ(L)| ≤ 1 — floors don't commute).
        let a0x2 = get_amount0_delta(a, b, liq << 1, false).unwrap();
        let slack0 = if a0x2 > a0 << 1 { a0x2 - (a0 << 1) } else { (a0 << 1) - a0x2 };
        prop_assert!(slack0 <= U256::from(1u64));
        let a1x2 = get_amount1_delta(a, b, liq << 1, false).unwrap();
        let slack1 = if a1x2 > a1 << 1 { a1x2 - (a1 << 1) } else { (a1 << 1) - a1x2 };
        prop_assert!(slack1 <= U256::from(1u64));
    }

    #[test]
    fn amount_delta_rounding_lattice(t in arb_tick(), liq in arb_liq()) {
        let a = get_sqrt_ratio_at_tick(t).unwrap();
        let b = get_sqrt_ratio_at_tick((t + 100).min(MAX_TICK)).unwrap();
        if a >= b {
            return Ok(());
        }
        // Ceil − floor ∈ {0, 1} for both sides: the rounding lattice.
        let a0_floor = get_amount0_delta(a, b, liq, false).unwrap();
        let a0_ceil = get_amount0_delta(a, b, liq, true).unwrap();
        prop_assert!(a0_ceil >= a0_floor && a0_ceil - a0_floor <= U256::from(1u64));
        let a1_floor = get_amount1_delta(a, b, liq, false).unwrap();
        let a1_ceil = get_amount1_delta(a, b, liq, true).unwrap();
        prop_assert!(a1_ceil >= a1_floor && a1_ceil - a1_floor <= U256::from(1u64));
    }

    #[test]
    fn swap_step_conserves_and_stays_in_range(
        t in arb_tick(),
        liq in arb_liq(),
        amount in arb_liq(),
        fee in arb_fee(),
    ) {
        let cur = get_sqrt_ratio_at_tick(t).unwrap();
        let target = get_sqrt_ratio_at_tick((t + 60).min(MAX_TICK)).unwrap();
        if cur >= target {
            return Ok(()); // !zeroForOne case: price must rise toward target
        }
        let (next, ain, out, fee_amt) =
            match compute_swap_step(cur, target, liq, amount, fee) {
                Some(x) => x,
                None => return Ok(()),
            };
        // Fee conservation: in + fee == remaining.
        prop_assert_eq!(ain + fee_amt, amount);
        // Price stays in [cur, target].
        prop_assert!(next >= cur && next <= target);
        // Delta/step agreement: in is the ceil token1 delta between cur and
        // next (pool-favorable); out is the floor token0 delta.
        let in_check = get_amount1_delta(cur, next, liq, true).unwrap();
        let out_check = get_amount0_delta(cur, next, liq, false).unwrap();
        prop_assert_eq!(ain, in_check);
        prop_assert_eq!(out, out_check);
    }

    #[test]
    fn next_price_input_monotone(t in arb_tick(), amount in arb_liq()) {
        let p = get_sqrt_ratio_at_tick(t).unwrap();
        let liq = U256::from(1_000_000u64);
        // !zeroForOne: price strictly increases with input.
        let n1 = get_next_sqrt_price_from_input(p, liq, amount, false).unwrap();
        prop_assert!(n1 > p);
        // zeroForOne: price strictly decreases.
        let n0 = get_next_sqrt_price_from_input(p, liq, amount, true).unwrap();
        prop_assert!(n0 < p);
    }
}

#[test]
fn tick_search_off_grid() {
    // Off-grid price between two adjacent ticks resolves to the lower tick.
    let t = 1000;
    let p_lo = get_sqrt_ratio_at_tick(t).unwrap();
    let p_hi = get_sqrt_ratio_at_tick(t + 1).unwrap();
    let mid = p_lo + (p_hi - p_lo) / U256::from(2u64);
    assert_eq!(get_tick_at_sqrt_ratio(mid).unwrap(), t);
}
