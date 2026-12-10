//! Property tests for REQ-AMM-002 (mulDiv) and REQ-AMM-003 (v2 amountOut).
//!
//! Invariants that matter for the differential gate (REQ-AMM-006):
//! agreement with the 512-bit reference model, floor-division exactness of
//! the v2 output, and monotonicity of the output in the input amount.

use proptest::prelude::*;
use ruint::aliases::{U256, U512};

use amm_core::{get_amount_out, mul_div, mul_div_rounding_up, narrow, widen};

fn arb_u256() -> impl Strategy<Value = U256> {
    (any::<u128>(), any::<u128>()).prop_map(|(hi, lo)| (U256::from(hi) << 128) | U256::from(lo))
}

/// Values below 2^128: small enough that `997 * a * ro` provably fits in
/// the 512-bit reference computation below.
///
/// Values below 2^96: with `997·a·ro ≤ 997·2^192 < 2^203`, the uint256
/// intermediates never overflow, so the reference comparisons below are
/// always in the non-reverting regime.
fn arb_u256_tiny() -> impl Strategy<Value = U256> {
    (any::<u64>(), any::<u32>()).prop_map(|(hi, lo)| (U256::from(hi) << 32) | U256::from(lo))
}

prop_compose! {
    fn arb_den()(d in any::<u128>()) -> U256 {
        // Non-zero denominator; bias small for realistic divisions.
        if d == 0 { U256::from(1u64) } else { U256::from(d) }
    }
}

proptest! {
    #[test]
    fn mul_div_agrees_with_512_reference(a in arb_u256(), b in arb_u256(), den in arb_den()) {
        let reference = (widen(a) * widen(b)) / widen(den);
        let fits = reference <= widen(U256::MAX);
        let got = mul_div(a, b, den);
        if fits {
            prop_assert_eq!(got, narrow(reference));
        } else {
            prop_assert_eq!(got, None);
        }
    }

    #[test]
    fn rounding_up_is_floor_plus_carry(a in arb_u256(), b in arb_u256(), den in arb_den()) {
        let product = widen(a) * widen(b);
        let d = widen(den);
        let floor = product / d;
        let carries = !(product % d).is_zero();
        let got = mul_div_rounding_up(a, b, den);
        if floor > widen(U256::MAX) || (floor == widen(U256::MAX) && carries) {
            prop_assert_eq!(got, None);
        } else {
            let expected = if carries { floor + U512::from(1u64) } else { floor };
            prop_assert_eq!(got, narrow(expected));
        }
    }

    #[test]
    fn v2_output_division_exact(
        amount_in in arb_u256_tiny(),
        reserve_in in arb_u256_tiny(),
        reserve_out in arb_u256_tiny(),
    ) {
        prop_assume!(!amount_in.is_zero() && !reserve_in.is_zero() && !reserve_out.is_zero());
        // Reference numerator/denominator in 512 bits. Skip cases where an
        // on-chain uint256 intermediate would overflow (the contract
        // reverts; there is no output to match).
        let in_wf = widen(amount_in) * U512::from(997u64);
        let num = in_wf * widen(reserve_out);
        prop_assume!(in_wf <= widen(U256::MAX));
        prop_assume!(num <= widen(U256::MAX));
        let out = get_amount_out(amount_in, reserve_in, reserve_out).unwrap();
        let den = widen(reserve_in) * U512::from(1000u64) + in_wf;
        // Exact floor division: this is the definition of bit-exactness
        // for one swap.
        prop_assert!(widen(out) * den <= num);
        prop_assert!((widen(out) + U512::from(1u64)) * den > num);
    }

    #[test]
    fn v2_output_monotone_in_input(
        amount_in in arb_u256(),
        reserve_in in arb_u256(),
        reserve_out in arb_u256(),
    ) {
        prop_assume!(amount_in < U256::MAX);
        let a = get_amount_out(amount_in, reserve_in, reserve_out);
        let b = get_amount_out(amount_in + U256::from(1u64), reserve_in, reserve_out);
        match (a, b) {
            (Some(x), Some(y)) => prop_assert!(x <= y),
            // None models revert; the only revert that can appear as the
            // input grows is uint256 overflow of amount_in * 997.
            (Some(_), None) => prop_assert!((amount_in + U256::from(1u64))
                .checked_mul(U256::from(997u64))
                .is_none(), "became None without an overflow of amountIn * 997"),
            _ => {}
        }
    }

    #[test]
    fn v2_library_requires_are_reverts(
        amount_in in arb_u256(),
        reserve_in in arb_u256(),
        reserve_out in arb_u256(),
    ) {
        let got = get_amount_out(amount_in, reserve_in, reserve_out);
        if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
            prop_assert_eq!(got, None);
        }
    }

    #[test]
    fn v2_amount_in_round_trip(
        amount_out in arb_u256_tiny(),
        reserve_in in arb_u256_tiny(),
        reserve_out in arb_u256_tiny(),
    ) {
        prop_assume!(!amount_out.is_zero() && !reserve_in.is_zero() && reserve_out > amount_out);
        let ain = amm_core::get_amount_in_with_fee(amount_out, reserve_in, reserve_out, 997, 1000)
            .unwrap();
        // getAmountIn's +1 guarantees the executed output is >= requested…
        let got = amm_core::get_amount_out_with_fee(ain, reserve_in, reserve_out, 997, 1000)
            .unwrap();
        prop_assert!(got >= amount_out);
        // …and minimal: one wei less input delivers AT MOST the requested
        // output (THM-9, ExactIn.lean). Non-strict `<=`: on exact
        // divisibility `(ro−o)·997 | ri·o·1000` the output at `ain − 1`
        // lands exactly on `amount_out` (research F1: 409/4446 cases), so
        // the falsifiable strict `<` was corrected to the proved bracket.
        if ain > U256::ZERO {
            let less = amm_core::get_amount_out_with_fee(
                ain - U256::from(1u64), reserve_in, reserve_out, 997, 1000,
            ).unwrap();
            prop_assert!(less <= amount_out);
        }
    }
}
