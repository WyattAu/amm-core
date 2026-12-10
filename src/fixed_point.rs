//! FullMath-equivalent multiplication with 512-bit intermediates.
//!
//! Spec: MATH-SPEC §5, REQ-AMM-002. Mirrors Uniswap v3 `FullMath.mulDiv`
//! floor semantics; reverts become `None`.
//!
//! ruint (1.x) deliberately lacks cross-width `From`/`TryFrom`, so
//! widening and narrowing go through limbs: `widen` zero-extends, `narrow`
//! returns `None` if any high limb is set.

use ruint::aliases::{U256, U512};

/// Zero-extend a 256-bit value to 512 bits.
pub fn widen(a: U256) -> U512 {
    let l = a.as_limbs();
    U512::from_limbs([l[0], l[1], l[2], l[3], 0, 0, 0, 0])
}

/// Narrow a 512-bit value to 256 bits; `None` if it does not fit.
pub fn narrow(q: U512) -> Option<U256> {
    let l = q.as_limbs();
    if l[4] | l[5] | l[6] | l[7] != 0 {
        return None;
    }
    Some(U256::from_limbs([l[0], l[1], l[2], l[3]]))
}

/// `floor(a * b / denominator)` with a full 512-bit intermediate (REQ-AMM-002).
///
/// Returns `None` when `denominator == 0` (on-chain: division-by-zero
/// revert) or when the quotient exceeds `U256::MAX` (on-chain: overflow
/// revert).
pub fn mul_div(a: U256, b: U256, denominator: U256) -> Option<U256> {
    if denominator.is_zero() {
        return None;
    }
    let product = widen(a) * widen(b);
    let den = widen(denominator);
    narrow(product / den)
}

/// `ceil(a * b / denominator)` (REQ-AMM-002), as in Uniswap v3
/// `mulDivRoundingUp`. Returns `None` on `denominator == 0` or overflow —
/// including when the rounded quotient is exactly `2^256`.
pub fn mul_div_rounding_up(a: U256, b: U256, denominator: U256) -> Option<U256> {
    let result = mul_div(a, b, denominator)?;
    let remainder = (widen(a) * widen(b)) % widen(denominator);
    if remainder.is_zero() {
        return Some(result);
    }
    // Overflow check before the increment, matching FullMath's
    // revert-on-carry semantics.
    if result == U256::MAX {
        return None;
    }
    result.checked_add(U256::from(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul_div_basic() {
        let a = U256::from(10_000_000u64);
        let b = U256::from(u64::MAX);
        let d = U256::from(3u64);
        // Reference computed with 512-bit arithmetic.
        let expected = (widen(a) * widen(b)) / widen(d);
        assert_eq!(mul_div(a, b, d), narrow(expected));
    }

    #[test]
    fn mul_div_zero_denominator_is_none() {
        assert_eq!(
            mul_div(U256::from(1u64), U256::from(1u64), U256::ZERO),
            None
        );
    }

    #[test]
    fn mul_div_max_inputs_no_overflow_of_product() {
        // The whole point of the 512-bit intermediate: MAX * MAX must not
        // wrap; the quotient of MAX*MAX/MAX is MAX.
        let m = U256::MAX;
        assert_eq!(mul_div(m, m, m), Some(m));
    }

    #[test]
    fn mul_div_overflow_reports_none() {
        // MAX*MAX/1 overflows U256 -> None (would revert on-chain).
        assert_eq!(mul_div(U256::MAX, U256::MAX, U256::from(1u64)), None);
    }

    #[test]
    fn rounding_up_exact_quotient_no_carry() {
        assert_eq!(
            mul_div_rounding_up(U256::from(9u64), U256::from(2u64), U256::from(6u64)),
            Some(U256::from(3u64))
        );
    }

    #[test]
    fn rounding_up_carries() {
        assert_eq!(
            mul_div_rounding_up(U256::from(10u64), U256::from(2u64), U256::from(6u64)),
            Some(U256::from(4u64))
        );
    }

    #[test]
    fn rounding_up_max_quotient_exact_is_some() {
        // MAX*MAX/MAX = MAX with zero remainder: no carry occurs, so this
        // is Some(MAX) — only a *rounded-up* quotient exceeding 2^256-1
        // overflows.
        assert_eq!(
            mul_div_rounding_up(U256::MAX, U256::MAX, U256::MAX),
            Some(U256::MAX)
        );
        // Genuinely overflowing round-up: floor is MAX+1 (overflows mul_div).
        assert_eq!(
            mul_div_rounding_up(U256::MAX, U256::MAX, U256::MAX - U256::from(1u64)),
            None
        );
    }
}
