# MATH-SPEC — trade-tester math core

Status: **normative** for `crates/amm-core` and `proofs/`.
Confidentiality: **public-safe** (this file contains no strategy material).
Requirement prefix: `REQ-AMM`. Theorem IDs: `THM-#`, each mirrored by a Lean
declaration in `proofs/TradeTester/` (`Cycle.lean` real model;
`IntegerBound.lean` and `ExactIn.lean` integer semantics).

## 1. Scope

The optimization core of the tester runs on a **real-valued model** of AMM
swap functions. The execution path runs on a **bit-exact integer model** of
the same AMMs. This spec fixes both models, the theorems that justify using
the real model to choose trade sizes, and the testing regime that binds the
two models together.

Non-goals (M0): v3/Algebra tick math (M1), stableswap invariants (M1+),
integer-semantics formalization in Lean (M2).

## 2. Definitions

**Pool (v2-style, real model).** A pool `p` has input reserve `x > 0`, output
reserve `y > 0`, and fee multiplier `γ ∈ (0, 1]` (Uniswap v2: `γ = 997/1000`).
The swap function for input `t`:

```text
s_p(t) = γ · t · y / (x + γ · t)          for t > 0        (REQ-AMM-004)
```

**Cycle.** For pools `p₁ … pₙ` (token A back to token A), the composed
output is `F = s_{p_n} ∘ ⋯ ∘ s_{p_1}` and the **profit function** is

```text
Π(t) = F(t) − t
```

Gas is deliberately excluded: it is a constant shift and does not move the
argmax (Decision D3).

**Pool (integer model).** Uniswap v2 `getAmountOut` semantics with floor
division (REQ-AMM-003); all products routed through `FullMath.mulDiv`
512-bit intermediates with floor rounding (REQ-AMM-002).

## 3. Decisions

- **D1 — Two models, two regimes.** Theorems THM-1..6 are proved on the
  real model (Lean). The integer model is *not* formalized in M0; it is
  bound to reality by differential testing (REQ-AMM-006) instead.
  Rationale: integer semantics formalization (M2) is high effort and the
  differential harness catches more real defects per hour.
- **D2 — Fee as multiplier.** All v2-style fees are modeled as `γ ∈ (0,1]`
  applied to the input. Forks with protocol fee-on-output are out of scope
  until M1.
- **D3 — Gas excluded from Π.** Constant offsets do not change argmax or
  the uniqueness/existence theorems. Net-profit gating happens at the
  simulation layer, not in the solver.
- **D4 — Domain.** Solver domain is `t > 0`. `t = 0` maps to zero output
  and is handled trivially by the caller.
- **D5 — No floating point in the execution path.** `f32`/`f64` are
  permitted in telemetry and curve plotting only (REQ-AMM-001).

## 4. Theorems (real model)

All statements are over `ℝ`; "on `(0,∞)`" means the set `Ioi 0`. Lean
counterparts live in `proofs/TradeTester/Cycle.lean`.

| ID | Statement | Lean name |
|---|---|---|
| THM-1 | For `γ, y, x > 0`, `s_p` is strictly monotone on `(0,∞)`. | `v2Out_strictMono` |
| THM-2 | For `γ, y, x > 0`, `s_p` is strictly concave on `(0,∞)` (stated in the weighted form `WStrictConcaveOn`). | `v2Out_wstrictConcave` |
| THM-3 | If `f` is strictly concave and strictly monotone on a convex set mapping it into itself, and `g` is strictly concave there, then `g ∘ f` is strictly concave. (Induction over pools ⇒ every cycle output `F` is strictly increasing and strictly concave.) | `wstrictConcave_comp` |
| THM-4 | `Π = F − id` is strictly concave on `(0,∞)`. | `wstrictConcave_sub_id` |
| THM-5 | A strictly concave function on a convex set has **at most one** maximizer. Hence the optimal input size `t*` is unique when it exists. | `wstrictConcave_max_unique` |
| THM-6 | For any `0 < δ ≤ B`, `Π` attains a maximum on `[δ, B]` (continuity + compactness). | `exists_max_profit` |
| THM-7 | **(M2)** The integer model never overestimates the real model: `intOut ≤ realOut` with no hypotheses. Conservative direction of Failure Mode 15: truncation can only destroy edges, never invent them. | `intOut_le_realOut` |
| THM-8 | **(M2)** Coverage: with `ro = o + k`, `k > 0`, the canonical `getAmountIn` input executes at least the requested output: `realOut(intIn o ri k) ≥ o` (k = reserve gap). | `intIn_covers` |
| THM-9 | **(M2)** Bracket-low, non-strict: `realOut(intIn o ri k − 1) ≤ o`. Equality is sharp: on exact divisibility `k·997 ∣ ri·o·1000` one wei less input delivers exactly `o` (§5.1, research F1). | `intIn_bracket_low` |

Justification chain (why Newton/Brent is sound here, spec §Solver): THM-3 ⇒
`F` strictly concave; THM-4 ⇒ `Π` strictly concave; THM-5 ⇒ the maximizer is
unique; THM-6 ⇒ it exists on every bounded search bracket; strict
concavity ⇒ any local maximizer is the global one, so bracketed 1-D search
converges to the global optimum.

## 5. Integer-model requirements

- **REQ-AMM-001** — No `f32`/`f64` anywhere in the execution path; fixed
  256-bit unsigned arithmetic only. Telemetry may convert for display.
- **REQ-AMM-002** — `mul_div(a, b, d)` implements `FullMath.mulDiv` floor
  semantics: 512-bit intermediate, floor division, `None` on `d = 0` or
  quotient overflow. `mul_div_rounding_up` as in Uniswap v3 `FullMath`,
  `None` instead of revert-on-overflow.
- **REQ-AMM-003** — `get_amount_out` is bit-exact with
  `UniswapV2Library.getAmountOut` (fee 997/1000 applied to input, single
  floor division at the end, 512-bit product). `None` models on-chain
  revert (zero reserves, addition overflow).
- **REQ-AMM-006** — Differential testbed (**shape conformance**): replay
  historical `Swap`/`Sync` logs; reconstruct per-swap balance deltas from
  the following `Sync` (direction- and word-layout-agnostic); for every
  formula-shaped swap verify the executed output is reproduced
  **bit-exactly** by the constant-product-with-input-fee formula for the
  swap's exact implied fee `g = out·ri / (in·(ro − out))`, with `g` inside
  a sanity band. This is deliberately venue-agnostic: 2026 mainnet
  v2-compatible venues run **dynamic fees** (measured 0.25%–0.35%
  wobble on DAI/WETH and WETH/USDT — Failure Mode 12 empirically), so a
  fixed-fee comparison would fail on every swap. Gate: conformance ≥ 99%
  over ≥ 1M swaps across ≥ 3 venues, zero unexplained mismatches, before
  any capital (spec §Milestones M0).

## 5.1 Exact-output inverse semantics (M2)

- **REQ-AMM-007** — `get_amount_in_with_fee` is bit-exact with the
  canonical `getAmountIn` semantics:
  `intIn = (ri·o·1000) / ((ro−o)·997) + 1` (floor division, then + 1),
  `None` on `o = 0 ∨ ri = 0 ∨ ro ≤ o` (on-chain revert). The `+1` is
  deliberate conservatism: it guarantees the executed swap delivers the
  requested output.

The v2/v3 differential harness classifies exact-output swaps (**E-class**)
by the output interval the canonical inverse induces. THM-8/THM-9 prove
that interval, upgrading the E-class predicate from documented heuristic
to proved semantics and closing Failure Mode 15's inverse direction
(extends THM-7).

With `intIn o ri k := (ri·o·1000) / (k·997) + 1` (k = reserve gap,
`ro = o + k`) and `realOut` as in THM-7, the **output bracket**
`realOut(intIn − 1) ≤ o ≤ realOut(intIn)`:

- **THM-8** (`intIn_covers`, `ExactIn.lean`) — coverage. Degenerate
  `ri = 0`: the pool pays `o + k` for 1 wei of input and `o + k ≥ o`
  holds trivially.
- **THM-9** (`intIn_bracket_low`, `ExactIn.lean`) — non-strict by design:
  when `k·997 ∣ ri·o·1000`, one wei less input delivers **exactly**
  `o` (research F1: 409/4,446 targeted divisibility cases, e.g.
  `o=1, ri=997, ro=1001`). The strict form `realOut(intIn − 1) < o` is
  provably false; the harness E-class predicate and the
  `v2_amount_in_round_trip` property test therefore use `≤`.

Empirical validation: 0 violations across 181,779 general + 4,446
targeted Fraction-exact sweeps (`.loop/research.md`, F1).

## 6. Acceptance criteria (M0)

1. `cargo test` green: property tests for REQ-AMM-002/003 (monotonicity,
   fee bound, reference-model agreement, overflow edges).
2. `lake build` green in `proofs/`: THM-1..6 machine-checked.
3. Differential harness compiles and runs against a live RPC endpoint
   (`#[ignore]`d by default; `TEST_RPC_URL` to enable). Exact-match rate
   reported; ≥ 1M-swap run tracked as an M0-exit artifact.
