# amm-core

Bit-exact AMM invariant math for EVM DEXs. Public-safe component of
`trade-tester` (spec: `docs/MATH-SPEC.md`).

* `fixed_point` — `FullMath.mulDiv` floor/round-up semantics with 512-bit
  intermediates (REQ-AMM-002).
* `v2` — Uniswap v2 `getAmountOut`, bit-exact; on-chain reverts map to
  `None` (REQ-AMM-003).
* `tests/properties.rs` — fee bound, monotonicity, 512-bit reference
  agreement.
* `tests/differential.rs` — replay real chain swaps and require exact
  match (REQ-AMM-006). Opt-in via `TEST_RPC_URL`.

No floating point anywhere in this crate (REQ-AMM-001). The
optimization-model theorems (strict concavity ⇒ unique optimal input
size) are machine-checked in `proofs/` (THM-1..6).

License: MIT OR Apache-2.0.
