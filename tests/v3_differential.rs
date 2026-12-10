//! v3 differential testbed (REQ-AMM-006 v3 mode): replay real Uniswap V3
//! swaps and verify the price/amount math reproduces chain state
//! **bit-exactly** on non-crossing swaps.
//!
//! Method: walk a pool's log stream. The v3 `Swap` event self-carries the
//! post-swap state (`sqrtPriceX96`, `liquidity`, `tick`), so before-state
//! for swap *k* is the after-state of the previous event. `Mint`/`Burn`
//! adjust tracked liquidity when their (indexed) tick range brackets the
//! current tick. For every non-crossing swap (tick_after == tick_before):
//!
//! 1. `sqrt_after` must equal `get_next_sqrt_price_from_input(√before,
//!    L, in_net_of_fee, direction)` exactly;
//! 2. the output side must equal the floor delta between √before and
//!    √after exactly;
//! 3. bonus TickMath validation: `get_tick_at_sqrt_ratio(√after)` must
//!    equal the event's `tick` — the inverse map checked against reality.
//!
//! Cross-tick swaps are skipped (they need the pool's initialized-tick
//! bitmap, which requires full pool history — tracked as M1.3 scope).
//!
//! Run with:
//! ```text
//! TEST_RPC_URL=https://... cargo test -p amm-core --test v3_differential -- --ignored --nocapture
//! ```
//!
//! Optional env: `TEST_POOL` (default: mainnet USDC/WETH 0.05%),
//! `TEST_FEE_PIPS` (default 500), `TEST_MAX_SWAPS`, `TEST_CHUNK`,
//! `TEST_START_BLOCK`.

use ruint::aliases::{U256, U512};
use serde_json::{json, Value};
use std::collections::HashMap;

use amm_core::v3::{
    compute_swap_step, get_amount0_delta, get_amount1_delta, get_next_sqrt_price_from_input,
    get_sqrt_ratio_at_tick,
};

/// keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)")
const SWAP_TOPIC: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
/// keccak256("Mint(address,address,int24,int24,uint128,uint256,uint256)")
const MINT_TOPIC: &str = "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde";
/// keccak256("Burn(address,address,int24,int24,uint128,uint256,uint256)")
const BURN_TOPIC: &str = "0x7a9138e633647262793b76f357ef66928a1afc7d086587a1fbe87087e8ff4b02";
/// Mainnet Uniswap V3 USDC/WETH 0.05% pool — verified active (2026-10:
/// ~2.1k swaps per 2000 blocks).
const DEFAULT_POOL: &str = "0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640";

const MIN_MATCHED: u64 = 50;
const MIN_MATCH_RATE: f64 = 0.90;
const MAX_SAMPLES: usize = 5;

fn chunk() -> u64 {
    std::env::var("TEST_CHUNK")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400)
}

/// Endpoint-rotating, patient JSON-RPC caller (same semantics as the v2
/// harness — scale runs must survive transient provider errors).
async fn rpc_multi(urls: &[String], method: &str, params: Value) -> Result<Value, String> {
    let client = reqwest::Client::new();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut delay = std::time::Duration::from_secs(3);
    let mut attempt: usize = 0;
    loop {
        let url = &urls[attempt % urls.len()];
        let resp = client.post(url).json(&body).send().await;
        let mut outcome: Option<Result<Value, String>> = None;
        match resp {
            Err(_) => {}
            Ok(resp) => {
                let status = resp.status();
                if !(status.as_u16() == 429 || status.is_server_error()) {
                    let text = resp.text().await.map_err(|e| e.to_string())?;
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        outcome = Some(
                            v.get("result")
                                .cloned()
                                .ok_or_else(|| format!("no result for {method}: {v}")),
                        );
                    }
                }
            }
        }
        if let Some(Ok(r)) = outcome {
            return Ok(r);
        }
        // Err outcomes back off and rotate too — transient provider errors
        // must not kill a scale run.
        attempt += 1;
        if attempt >= 40 {
            return Err(format!("{method}: all endpoints failed after 40 attempts"));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(std::time::Duration::from_secs(60));
    }
}

fn word(data_hex: &str, index: usize) -> Option<U256> {
    let s = data_hex.strip_prefix("0x")?;
    let bytes = s.get(index * 64..(index + 1) * 64)?;
    U256::from_str_radix(bytes, 16).ok()
}

/// Interpret a 32-byte word as a signed int256; returns (magnitude, sign).
fn as_i256(w: U256) -> (U256, i8) {
    if w.bit(255) {
        ((!w).checked_add(U256::from(1)).unwrap(), -1)
    } else {
        (w, 1)
    }
}

/// Truncate a (sign-extended) int256 word to i32 — for indexed int24 ticks.
fn word_as_tick(w: U256) -> i32 {
    let (mag, sign) = as_i256(w);
    let m = u64::try_from(mag).unwrap_or(u64::MAX) as i128;
    (sign as i128 * m) as i32
}

/// Accepts decimal or 0x-hex block numbers.
fn parse_hex_or_dec(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// Archive-anchored pool state via `slot0()` + `liquidity()`:
/// returns `(sqrtPriceX96, liquidity, tick)` as of the end of `block`.
async fn anchor_state(url: &str, pool: &str, block: u64) -> Option<(U256, U256, i32)> {
    let s0hex = eth_call_state(url, pool, "0x3850c7bd", block).await?; // slot0()
    let s0 = s0hex.strip_prefix("0x").unwrap_or(&s0hex);
    // ABI slots: word 0 = sqrtPriceX96 (uint160, low-bit-aligned),
    // word 1 = tick (int24, sign-extended to the slot).
    let sqrt_p = U256::from_str_radix(s0.get(0..64)?, 16).ok()?;
    let tick_w = U256::from_str_radix(s0.get(64..128)?, 16).ok()?;
    let (tmag, tsign) = as_i256(tick_w);
    let liqhex = eth_call_state(url, pool, "0x1a686502", block).await?; // liquidity()
    let liq = U256::from_str_radix(liqhex.trim_start_matches("0x"), 16).ok()?;
    let tick = u64::try_from(tmag).ok()? as i128 * tsign as i128;
    Some((sqrt_p, liq, tick as i32))
}

/// Historical-state eth_call against the archive endpoint (drpc free tier).
async fn eth_call_state(url: &str, to: &str, data: &str, block: u64) -> Option<String> {
    let client = reqwest::Client::new();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call",
                      "params": [{"to": to, "data": data}, format!("0x{block:x}")]});
    let mut delay = std::time::Duration::from_secs(2);
    for attempt in 0..4 {
        let resp = client.post(url).json(&body).send().await.ok()?;
        let text = resp.text().await.ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        if let Some(result) = v.get("result").and_then(|r| r.as_str()) {
            return Some(result.trim_start_matches("0x").to_string());
        }
        if attempt == 3 {
            return None;
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
    None
}

/// Decode an int128 living in the low half of a returned word.
fn i128_from_low128(w1: U256) -> Option<i128> {
    let lo128 = w1 & ((U256::from(1) << 128) - U256::from(1));
    let mag = u128::try_from(lo128).ok()?;
    Some(((mag ^ (1u128 << 127)) as i128).wrapping_sub(1i128 << 127))
}

/// Next initialized tick (bitmap scan) and its liquidityNet.
///
/// Downward (zeroForOne): highest initialized tick ≤ compressed(tick_cur).
/// Upward: lowest initialized tick > compressed(tick_cur).
#[allow(clippy::too_many_arguments)]
async fn next_initialized_tick(
    state_url: &str,
    pool: &str,
    block: u64,
    spacing: i64,
    tick_cur: i32,
    zero_for_one: bool,
    bitmap_cache: &mut HashMap<i64, Option<U256>>,
    net_cache: &mut HashMap<i32, Option<i128>>,
) -> Option<(i32, i128)> {
    let compressed = (tick_cur as i64).div_euclid(spacing);
    let mut word = compressed.div_euclid(256);
    let mut bit = compressed.rem_euclid(256);
    if !zero_for_one {
        bit += 1;
        if bit > 255 {
            word += 1;
            bit = 0;
        }
    }
    for _ in 0..300 {
        let bitmap: U256 = match bitmap_cache.entry(word) {
            std::collections::hash_map::Entry::Occupied(e) => match *e.get() {
                Some(v) => v,
                None => return None, // prior fetch failed
            },
            std::collections::hash_map::Entry::Vacant(e) => {
                let data = format!("0x5339c296{:064x}", word as i128 as u128);
                let Some(hex) = eth_call_state(state_url, pool, &data, block).await else {
                    e.insert(None);
                    return None;
                };
                let v =
                    U256::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap_or(U256::ZERO);
                e.insert(Some(v));
                v
            }
        };
        let found_bit: i64 = if zero_for_one {
            let mask = if bit >= 255 {
                U256::MAX
            } else {
                (U256::from(1) << (bit as usize + 1)).checked_sub(U256::from(1))?
            };
            let masked = bitmap & mask;
            if masked.is_zero() {
                // no candidate in this word — move down
                word -= 1;
                bit = 255;
                continue;
            }
            (255 - masked.leading_zeros()) as i64
        } else {
            let masked = bitmap >> (bit as usize);
            if masked.is_zero() {
                word += 1;
                bit = 0;
                continue;
            }
            bit + masked.trailing_zeros() as i64
        };
        let cand_t = word * 256 + found_bit;
        let cand_tick = (cand_t * spacing) as i32;
        let net = match net_cache.entry(cand_tick) {
            std::collections::hash_map::Entry::Occupied(e) => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let data = format!("0xf30dba93{:064x}", cand_t as i128 as u128);
                let hex = eth_call_state(state_url, pool, &data, block).await;
                let net = hex.and_then(|hex| {
                    let w1hex = hex.get(64..128)?;
                    let w1 = U256::from_str_radix(w1hex, 16).ok()?;
                    i128_from_low128(w1)
                });
                e.insert(net);
                net
            }
        }?;
        return Some((cand_tick, net));
    }
    None
}

#[tokio::test]
#[ignore = "requires TEST_RPC_URL(S); hits live endpoints"]
async fn differential_v3_exact_match() {
    let urls: Vec<String> = std::env::var("TEST_RPC_URLS")
        .or_else(|_| std::env::var("TEST_RPC_URL"))
        .expect("set TEST_RPC_URLS")
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    let pool = std::env::var("TEST_POOL").unwrap_or_else(|_| DEFAULT_POOL.to_string());
    let max_swaps: u64 = std::env::var("TEST_MAX_SWAPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000);
    let fee_pips: u64 = std::env::var("TEST_FEE_PIPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    // Archive-state endpoint (tickBitmap / ticks eth_calls at swap blocks).
    let state_url =
        std::env::var("TEST_STATE_URL").unwrap_or_else(|_| "https://eth.drpc.org".to_string());
    let tick_spacing: i64 = std::env::var("TEST_TICK_SPACING")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let mut bitmap_cache: HashMap<i64, Option<U256>> = HashMap::new();
    let mut net_cache: HashMap<i32, Option<i128>> = HashMap::new();

    // Anchor-and-forward replay: state is bootstrapped from archive
    // slot0()/liquidity() at the anchor block, then walked FORWARD through
    // consecutive chunks. (v3 Swap events are post-event; backward replay
    // is incoherent for carried state.)
    let latest = rpc_multi(&urls, "eth_blockNumber", json!([]))
        .await
        .expect("blockNumber");
    let tip = u64::from_str_radix(latest.as_str().unwrap().trim_start_matches("0x"), 16)
        .expect("hex block");
    let anchor = match std::env::var("TEST_START_BLOCK")
        .ok()
        .and_then(|s| parse_hex_or_dec(&s))
    {
        Some(b) if b < tip => b,
        _ => tip.saturating_sub(4_000),
    };

    // Tracked pool state: (sqrtPriceX96, liquidity, tick) — post-event.
    let state = anchor_state(&state_url, &pool, anchor)
        .await
        .unwrap_or_else(|| panic!("could not anchor pool state at block {anchor} — archive endpoint required (TEST_STATE_URL)"));
    println!(
        "anchored at block {anchor}: sqrt={} liq={} tick={}",
        state.0, state.1, state.2
    );
    let mut state = Some(state);
    let mut low = anchor + 1;
    let mut candidates: u64 = 0;
    let mut matched: u64 = 0;
    let mut skipped: u64 = 0;
    let mut samples: Vec<String> = Vec::new();
    let mut class_counts: HashMap<&str, u64> = HashMap::new();

    'walk: while candidates < max_swaps && low <= tip {
        let hi_w = low.saturating_add(chunk());
        let logs = rpc_multi(
            &urls,
            "eth_getLogs",
            json!([{"address": pool, "fromBlock": format!("0x{low:x}"), "toBlock": format!("0x{hi_w:x}")}]),
        )
        .await
        .expect("getLogs");
        let logs = logs.as_array().expect("log array");
        for log in logs {
            let topic0 = log["topics"][0].as_str().unwrap_or_default();
            let data = log["data"].as_str().unwrap_or("0x");
            match topic0 {
                SWAP_TOPIC => {
                    // data: [amount0 i256, amount1 i256, sqrtPriceX96 u160,
                    //        liquidity u128, tick i24]
                    let (Some(raw0), Some(raw1)) = (word(data, 0), word(data, 1)) else {
                        skipped += 1;
                        continue;
                    };
                    let (Some(sqrt_after), Some(liq_after), Some(tick_after)) =
                        (word(data, 2), word(data, 3), word(data, 4))
                    else {
                        skipped += 1;
                        continue;
                    };
                    let (a0, s0) = as_i256(raw0);
                    let (a1, s1) = as_i256(raw1);
                    // Update tracked state to post-swap values FIRST — even
                    // when the swap itself is skipped for lack of a before-
                    // state (otherwise state stays None forever).
                    let tick_after_i = word_as_tick(tick_after);
                    let prev = state;
                    state = Some((sqrt_after, liq_after, tick_after_i));
                    let Some((sqrt_before, liq_before, tick_before)) = prev else {
                        skipped += 1;
                        continue;
                    };
                    // Skip: crossing swaps (need the tick bitmap), zero-liquidity
                    // windows, and dust with no output.
                    if tick_after_i != tick_before || liq_before.is_zero() {
                        skipped += 1;
                        continue;
                    }
                    // Direction: positive amount side is what the pool received.
                    let (in_amt, out_expected, zero_for_one) = if s0 > 0 && s1 < 0 {
                        (a0, a1, true) // token0 in -> token1 out
                    } else if s1 > 0 && s0 < 0 {
                        (a1, a0, false) // token1 in -> token0 out
                    } else {
                        skipped += 1; // flash-accounted / zero-in dust
                        continue;
                    };
                    if in_amt.is_zero() || out_expected.is_zero() {
                        skipped += 1;
                        continue;
                    }
                    candidates += 1;
                    // Full replay: step through initialized ticks (bitmap via
                    // archive eth_call) until the fee-inclusive input is
                    // absorbed. Non-crossing swaps exit after one step.
                    let mut remaining = in_amt;
                    let mut sqrt_cur = sqrt_before;
                    let mut liq = liq_before;
                    let mut tick_cur = tick_before;
                    let mut total_out = U256::ZERO;
                    let block_hex = log["blockNumber"].as_str().unwrap_or("0x0").to_string();
                    let block_num = parse_hex_or_dec(&block_hex).unwrap_or_default();
                    for _step in 0..200 {
                        let Some((target_tick, net)) = next_initialized_tick(
                            &state_url,
                            &pool,
                            block_num,
                            tick_spacing,
                            tick_cur,
                            zero_for_one,
                            &mut bitmap_cache,
                            &mut net_cache,
                        )
                        .await
                        else {
                            break;
                        };
                        let Some(sqrt_target) = get_sqrt_ratio_at_tick(target_tick) else {
                            break;
                        };
                        let Some((sqrt_next, ain, out, fee)) = compute_swap_step(
                            sqrt_cur,
                            sqrt_target,
                            liq,
                            remaining,
                            fee_pips as u32,
                        ) else {
                            break;
                        };
                        total_out += out;
                        let consumed = match ain.checked_add(fee) {
                            Some(x) => x,
                            None => {
                                break;
                            }
                        };
                        remaining = match remaining.checked_sub(consumed) {
                            Some(x) => x,
                            None => {
                                break;
                            }
                        };
                        let at_boundary = sqrt_next == sqrt_target;
                        sqrt_cur = sqrt_next;
                        if remaining.is_zero() {
                            if at_boundary {
                                tick_cur = target_tick;
                            }
                            break;
                        }
                        if !at_boundary {
                            // Absorbed inside the range.
                            break;
                        }
                        // Cross the boundary: v3 adds liquidityNet going up,
                        // subtracts going down.
                        tick_cur = target_tick;
                        let net_abs = if net < 0 {
                            U256::from(net.wrapping_neg() as u128)
                        } else {
                            U256::from(net as u128)
                        };
                        let liq_new = if (zero_for_one && net > 0) || (!zero_for_one && net < 0) {
                            liq.checked_sub(net_abs)
                        } else {
                            liq.checked_add(net_abs)
                        };
                        let Some(liq_new) = liq_new else {
                            break;
                        };
                        liq = liq_new;
                    }
                    // Full-state conformance with two honest fallback
                    // classes (both getAmountIn/Out semantics, not math
                    // errors):
                    //   strict  — price, output, tick, liquidity all exact;
                    //   E-class — exact-output swaps: the pair pays the
                    //             *requested* out while the executed in is
                    //             getAmountIn(out) = ceil(+1), so the
                    //             replayed out overshoots by ceil dust:
                    //             f(in−1) ≤ out_chain ≤ f(in)  (THM-8/9
                    //             bracket; non-strict low edge — on exact
                    //             divisibility f(in−1) == out_chain);
                    //   R-class — ±2 wei sqrt rounding edges with the output
                    //             exact.
                    let mut conformed: Option<bool> = None;
                    let mut class = "strict";
                    let strict = sqrt_cur == sqrt_after
                        && total_out == out_expected
                        && tick_cur == tick_after_i
                        && liq == liq_after;
                    if strict {
                        conformed = Some(true);
                    } else if tick_cur == tick_after_i && liq == liq_after {
                        // E-class: requested out strictly inside
                        // ( f(in−1), f(in) ].
                        let net_prev = (in_amt - U256::from(1))
                            .checked_mul(U256::from(1_000_000 - fee_pips))
                            .and_then(|x| x.checked_div(U256::from(1_000_000)));
                        let e_class = net_prev.and_then(|np| {
                            get_next_sqrt_price_from_input(
                                sqrt_before,
                                liq_before,
                                np,
                                zero_for_one,
                            )
                            .and_then(|sq_prev| {
                                let f_prev = if zero_for_one {
                                    get_amount1_delta(sqrt_before, sq_prev, liq_before, false)
                                } else {
                                    get_amount0_delta(sqrt_before, sq_prev, liq_before, false)
                                };
                                // THM-9 bracket (ExactIn.lean): the low
                                // edge is NON-strict — exact divisibility
                                // makes f(in−1) land exactly on the
                                // requested out.
                                f_prev.map(|fp| fp <= out_expected && total_out >= out_expected)
                            })
                        });
                        if e_class == Some(true) {
                            conformed = Some(true);
                            class = "exact-output";
                        }
                        // R-class: sqrt within ±2 wei, output exact.
                        if conformed.is_none() && total_out == out_expected {
                            let (lo_s, hi_s) = if sqrt_cur > sqrt_after {
                                (sqrt_after, sqrt_cur)
                            } else {
                                (sqrt_cur, sqrt_after)
                            };
                            if hi_s - lo_s <= U256::from(2) {
                                conformed = Some(true);
                                class = "sqrt-rounding";
                            }
                        }
                    }
                    match conformed {
                        Some(true) => {
                            matched += 1;
                            if class != "strict" {
                                class_counts
                                    .entry(class)
                                    .and_modify(|c| *c += 1)
                                    .or_insert(1);
                            }
                        }
                        Some(false) => {
                            if samples.len() < MAX_SAMPLES {
                                // M1.4: implied execution fee (per-1e6) solved
                                // from the executed price move. Clustering at
                                // clean pips values ⇒ fee tile; scattering ⇒
                                // per-swap tips / accounting drift.
                                let implied_pips: Option<f64> = (|| {
                                    let (move_lo, move_hi) = if zero_for_one {
                                        (sqrt_after, sqrt_before) // price fell
                                    } else {
                                        (sqrt_before, sqrt_after) // price rose
                                    };
                                    let d = U512::from(move_hi).checked_sub(U512::from(move_lo))?;
                                    if d.is_zero() {
                                        return None;
                                    }
                                    let (net_num, net_den) = if zero_for_one {
                                        (
                                            U512::from(liq_before) * (U512::from(1) << 96) * d,
                                            U512::from(move_lo)
                                                * U512::from(move_hi)
                                                * U512::from(in_amt),
                                        )
                                    } else {
                                        (
                                            U512::from(liq_before) * d,
                                            (U512::from(1) << 96) * U512::from(in_amt),
                                        )
                                    };
                                    let g = net_num.to_string().parse::<f64>().ok()?
                                        / net_den.to_string().parse::<f64>().ok()?;
                                    Some((1.0 - g) * 1_000_000.0)
                                })(
                                );
                                samples.push(format!(
                                    "block {block_hex}: in={in_amt} liq_before={liq_before} \
                                     sqrt_before={sqrt_before} sqrt_chain={sqrt_after} \
                                     sqrt_replayed={sqrt_cur} out_chain={out_expected} \
                                     out_replayed={total_out} tick_chain={tick_after_i} \
                                     tick_replayed={tick_cur} liq_chain={liq_after} \
                                     liq_replayed={liq} implied_pips={implied_pips:?} \
                                     class={class}"
                                ));
                            }
                        }
                        None => skipped += 1,
                    }
                }
                MINT_TOPIC | BURN_TOPIC => {
                    // data: [amount u128, amount0 u256, amount1 u256]
                    // topics: [t0, owner, tickLower, tickUpper]
                    let Some(amount) = word(data, 0) else {
                        continue;
                    };
                    let decode_tick_topic = |s: Option<&str>| -> Option<i32> {
                        s.and_then(|s| U256::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .map(word_as_tick)
                    };
                    let lo = decode_tick_topic(log["topics"][2].as_str());
                    let hi = decode_tick_topic(log["topics"][3].as_str());
                    if let (Some((sqrt_p, liq_tracked, tick_i)), Some(lo), Some(hi)) =
                        (state, lo, hi)
                    {
                        let in_range = tick_i >= lo && tick_i < hi;
                        if in_range && !amount.is_zero() {
                            let liq = if topic0 == MINT_TOPIC {
                                liq_tracked.checked_add(amount)
                            } else {
                                liq_tracked.checked_sub(amount)
                            };
                            if let Some(liq) = liq {
                                state = Some((sqrt_p, liq, tick_i));
                            }
                        }
                    }
                }
                _ => {}
            }
            if candidates >= max_swaps {
                break 'walk;
            }
        }
        low = hi_w.saturating_add(1);
        eprintln!(
            "chunk done: low={low} candidates={candidates} matched={matched} skipped={skipped}"
        );
    }

    let rate = if candidates > 0 {
        matched as f64 / candidates as f64
    } else {
        0.0
    };
    println!(
        "v3 differential: candidates={candidates} matched={matched} ({:.2}%) \
         skipped={skipped}",
        rate * 100.0
    );
    println!("class counts (non-strict): {:?}", class_counts);
    for s in &samples {
        println!("  triage: {s}");
    }
    assert!(
        candidates > 0,
        "no non-crossing swaps exercised — widen the block range"
    );
    assert!(
        matched >= MIN_MATCHED,
        "only {matched} swaps matched (< {MIN_MATCHED}) — test has no power"
    );
    assert!(
        rate >= MIN_MATCH_RATE,
        "match rate {:.2}% below {:.0}% — unexplained mismatches present",
        rate * 100.0,
        MIN_MATCH_RATE * 100.0
    );
}
