//! Uniswap v2 `getAmountOut`, bit-exact (REQ-AMM-003).
//!
//! Matches `UniswapV2Library.getAmountOut` / the pair contract's `swap`
//! amount computation exactly, including revert conditions:
//!
//! ```text
//! amountInWithFee = amountIn * 997
//! numerator       = amountInWithFee * reserveOut
//! denominator     = reserveIn * 1000 + amountInWithFee
//! amountOut       = numerator / denominator        (single floor division)
//! ```
//!
//! The fee factor is kept exact (997·a, not floor(0.997·a)) — flooring
//! early produces an output the chain would never produce. On-chain
//! reverts map to `None`: the library's `require`s (zero input / zero
//! reserves) and uint256 multiplication overflow in any intermediate.

use ruint::aliases::U256;

/// Numerator of the v2 LP fee (0.3%): fee multiplier `997/1000` (D2).
pub const V2_FEE_NUMERATOR: u64 = 997;

/// Denominator of the v2 LP fee.
pub const V2_FEE_DENOMINATOR: u64 = 1000;

/// Output amount of a v2-style swap with an explicit fee tier.
///
/// `out = fee_num·a·reserve_out / (fee_den·reserve_in + fee_num·a)` with
/// the product held in 512 bits and one final floor division — the
/// constant-product family's common shape (Uniswap v2: 997/1000,
/// PancakeSwap v2: 9975/10000, SushiSwap: 997/1000).
///
/// `None` models on-chain revert: `require(amountIn > 0)`,
/// `require(reserveIn > 0 && reserveOut > 0)`, or uint256 overflow of
/// `amountIn · fee_num`, `· reserve_out`, or `reserve_in · fee_den + …`.
///
/// Proof coverage (MATH-SPEC §5): THM-7 (`IntegerBound.lean`) — the
/// integer output never exceeds the exact-rational output,
/// `intOut ≤ realOut`; THM-8/THM-9 (`ExactIn.lean`) — with
/// `intIn = getAmountIn(o)` the executed output brackets the requested
/// one, `realOut(intIn − 1) ≤ o ≤ realOut(intIn)`.
pub fn get_amount_out_with_fee(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_num: u64,
    fee_den: u64,
) -> Option<U256> {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
        // INSUFFICIENT_INPUT_AMOUNT / INSUFFICIENT_LIQUIDITY reverts.
        return None;
    }
    let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_num))?;
    let numerator = amount_in_with_fee.checked_mul(reserve_out)?;
    let denominator = reserve_in
        .checked_mul(U256::from(fee_den))?
        .checked_add(amount_in_with_fee)?;
    // denominator > 0 is guaranteed here (reserveIn > 0), and the division
    // cannot overflow because the quotient is <= numerator.
    Some(numerator / denominator)
}

/// Input amount required for `amount_out` of a v2-style swap, bit-exact
/// with canonical `getAmountIn` semantics: ceil-division plus the +1
/// increment, `None` on the same revert conditions as
/// [`get_amount_out_with_fee`] (and `reserve_out <= amount_out`).
///
/// Proof coverage (MATH-SPEC THM-8/THM-9, `proofs/TradeTester/ExactIn.lean`):
/// the +1 is load-bearing — it makes the executed output **cover** the
/// requested output (`realOut(intIn) ≥ o`, THM-8) while one wei less input
/// delivers **at most** the requested output (`realOut(intIn − 1) ≤ o`,
/// THM-9, non-strict: on exact divisibility `(ro−o)·997 ∣ ri·o·1000` the
/// output at `intIn − 1` lands exactly on `o`).
pub fn get_amount_in_with_fee(
    amount_out: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_num: u64,
    fee_den: u64,
) -> Option<U256> {
    if amount_out.is_zero() || reserve_in.is_zero() || reserve_out <= amount_out {
        return None;
    }
    let numerator = reserve_in
        .checked_mul(U256::from(amount_out))?
        .checked_mul(U256::from(fee_den))?;
    let denominator = reserve_out
        .checked_sub(amount_out)?
        .checked_mul(U256::from(fee_num))?;
    Some(numerator / denominator + U256::from(1))
}

/// Output amount of a Uniswap v2 swap (0.30% fee), bit-exact with
/// on-chain math. See [`get_amount_out_with_fee`] for the general tier.
pub fn get_amount_out(amount_in: U256, reserve_in: U256, reserve_out: U256) -> Option<U256> {
    get_amount_out_with_fee(
        amount_in,
        reserve_in,
        reserve_out,
        V2_FEE_NUMERATOR,
        V2_FEE_DENOMINATOR,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_input_is_revert() {
        // Library: require(amountIn > 0).
        let ri = U256::from(1_000_000u64);
        let ro = U256::from(1_000_000u64);
        assert_eq!(get_amount_out(U256::ZERO, ri, ro), None);
    }

    #[test]
    fn zero_reserves_is_revert() {
        // Library: require(reserveIn > 0 && reserveOut > 0).
        assert_eq!(
            get_amount_out(U256::from(5u64), U256::ZERO, U256::from(7u64)),
            None
        );
        assert_eq!(
            get_amount_out(U256::from(5u64), U256::from(7u64), U256::ZERO),
            None
        );
    }

    #[test]
    fn fee_bound_small_case() {
        // 1 wei in against huge reserves: floor(997 / 1000) = 0.
        let ri = U256::from(u128::MAX);
        let ro = U256::from(u128::MAX);
        assert_eq!(get_amount_out(U256::from(1u64), ri, ro), Some(U256::ZERO));
    }

    #[test]
    fn reference_small_case() {
        // a=1000, ri=1_000_000, ro=1_000_000:
        // inWithFee = 997_000; num = 997_000 * 1_000_000 = 997_000_000_000;
        // den = 1_000_000*1000 + 997_000 = 1_000_997_000;
        // out = floor(997_000_000_000 / 1_000_997_000) = 996.
        let a = U256::from(1000u64);
        let ri = U256::from(1_000_000u64);
        let ro = U256::from(1_000_000u64);
        assert_eq!(get_amount_out(a, ri, ro), Some(U256::from(996u64)));
    }

    #[test]
    fn intermediate_overflow_is_revert() {
        // amountIn * 997 overflowing uint256 reverts on-chain.
        let huge = U256::MAX / U256::from(500u64);
        let ri = U256::from(1u64);
        let ro = U256::from(1u64);
        assert_eq!(get_amount_out(huge, ri, ro), None);
    }
}
