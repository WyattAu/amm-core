# AGENTS.md — amm-core

Bit-exact AMM invariant math (EVM DEXs), split from trade-tester's math
core (public-safe per docs/MATH-SPEC.md). Spec -> proof -> execution:
every function cites its REQ-AMM in comments; the Lean theorems live in
trade-tester's proofs/ (THM-1..9, referenced by number).

## Hard rules

1. **No floating point anywhere** (REQ-AMM-001). Integer/512-bit
   intermediates only.
2. Bit-exactness is the contract: any change must keep the
   differential testbed (tests/differential.rs, TEST_RPC_URL opt-in)
   at 100% conformance on the replay corpus.
3. Rounding direction is part of the API: floor for user-out, round-up
   for required-in. Never "simplify" a rounding without a MATH-SPEC
   change.
4. Every public function cites its REQ-AMM in a doc comment.
5. CI is the shared rust-kit workflow, tier a.

## Known traps

- The differential tests are #[ignore]d and need TEST_RPC_URL; green CI
  does NOT mean the replay ran.
- ruint's checked ops hide overflow differently per method: prefer
  explicit checked_* with documented error mapping.
