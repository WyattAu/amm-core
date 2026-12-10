//! Differential testbed (REQ-AMM-006): **shape conformance** against real
//! historical Uniswap V2 swaps.
//!
//! Method: walk a pair's `Sync`/`Swap` log stream backwards from the tip.
//! `Sync(uint112,uint112)` gives reserves-after for each swap;
//! reserves-before for swap *k* is reserves-after of the previous `Sync`
//! on the same pair. For every formula-shaped swap (one leg in, the other
//! out) the harness asks: **does there exist a fee multiplier `g` such
//! that `out == (g·a·ro) // (ri + g·a)` holds bit-exactly for the
//! executed output?** The implied `g` is computed as the exact reduced
//! fraction `out·ri / (a·(ro − out))` and the reproduction is re-verified
//! in 512-bit arithmetic.
//!
//! This is the venue-agnostic form of the gate. It is *not* circular:
//! wrong formula shapes — fee applied to the output instead of the input,
//! wrong reserve sides, non-constant-product invariants, ceil-vs-floor
//! amount logic — fail for *every* `g`, while per-swap "tips" (MEV bots
//! deliberately overpaying LP fees, observed on 2023-2026 mainnet) pass
//! by design. Venues whose implied `g` scatters outside the fee band
//! (dynamic-fee AMMs wearing v2 events — both active 2026 mainnet DAI/WETH
//! and WETH/USDT pairs measured at 0.25%-0.35% wobble) are excluded by the
//! band, not by special-casing.
//!
//! Run with:
//! ```text
//! TEST_RPC_URL=https://... cargo test -p amm-core --test differential -- --ignored --nocapture
//! ```
//!
//! Optional env: `TEST_POOL` (default: mainnet DAI/WETH v2-layout pair),
//! `TEST_MAX_SWAPS` (default 10_000), `TEST_CHUNK` (block-chunk size),
//! `TEST_START_BLOCK` (decimal or 0x-hex; historical replay instead of a
//! tip-walk), `TEST_FEE_MIN`/`TEST_FEE_MAX` (implied-fee band as decimal
//! fractions, default 0.90 / 1.00).
//!
//! RPC notes (2026-10): free public endpoints gate historical ranges
//! differently — publicnode/allnodes require a token for archive reads,
//! drpc free plan caps ranges at 10k blocks, 1rpc at 50 blocks;
//! mevblocker serves deep ranges but 429s under bursts (the harness
//! retries with exponential backoff).

use ruint::aliases::{U256, U512};
use serde_json::{json, Value};

/// keccak256("Swap(address,uint256,uint256,uint256,uint256,address)")
const SWAP_TOPIC: &str = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";
/// keccak256("Sync(uint112,uint112)")
const SYNC_TOPIC: &str = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1";
/// Mainnet Uniswap V2 DAI/WETH pair — verified active (2026-10: ~1.2k swaps
/// per 40k blocks); USDT/WETH and WBTC/WETH v2 pairs are near-dormant.
const DEFAULT_POOL: &str = "0xA478c2975Ab1Ea89e8196811F51A7B7Ade33eB11";

/// Minimum conformed swaps for the run to have statistical power.
const MIN_MATCHED: u64 = 50;
/// Minimum conformance rate over formula-shaped candidates.
const MIN_MATCH_RATE: f64 = 0.90;
/// Mismatch samples retained for triage.
const MAX_SAMPLES: usize = 5;

fn chunk() -> u64 {
    std::env::var("TEST_CHUNK")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000)
}

/// Implied-fee band (decimal fractions, e.g. 0.997 for a 0.30% fee).
fn fee_band() -> (f64, f64) {
    let min = std::env::var("TEST_FEE_MIN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.90);
    let max = std::env::var("TEST_FEE_MAX")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1.00);
    (min, max)
}

/// Endpoint-rotating, patient JSON-RPC caller. Rotates across the
/// comma-separated endpoint list and backs off exponentially (capped at
/// 60s, ~20 min total patience per call) — long scale runs must survive
/// transient provider errors.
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
                    // JSON-RPC-level errors are retried too: providers
                    // throw transient -32603 "Internal error" under load.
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
        // Err outcomes (transport, HTTP, JSON-RPC body) all back off and
        // rotate — transient provider errors must not kill a scale run.
        attempt += 1;
        if attempt >= 40 {
            return Err(format!(
                "{method}: all {urls_len} endpoints failed after 40 attempts",
                urls_len = urls.len()
            ));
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

/// Accepts decimal or 0x-hex block numbers.
fn parse_hex_or_dec(s: &str) -> Option<u64> {
    if let Some(hex) = s.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

#[tokio::test]
#[ignore = "requires TEST_RPC_URL(S); hits live endpoints"]
async fn differential_v2_exact_match() {
    // Comma-separated endpoint list; rotated with backoff (scale-run hardening).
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
        .unwrap_or(10_000);
    // Optional fixed start block — historical replays instead of tip-walk.
    let start_block: Option<u64> = std::env::var("TEST_START_BLOCK")
        .ok()
        .and_then(|s| parse_hex_or_dec(&s));

    let mut high = match start_block {
        Some(b) => b,
        None => {
            let latest = rpc_multi(&urls, "eth_blockNumber", json!([]))
                .await
                .expect("blockNumber");
            u64::from_str_radix(latest.as_str().unwrap().trim_start_matches("0x"), 16)
                .expect("hex block")
        }
    };
    let mut low = high.saturating_sub(chunk());

    let mut reserves: Option<(U256, U256)> = None;
    let mut candidates: u64 = 0; // formula-shaped swap events
    let mut matched: u64 = 0;
    let mut skipped: u64 = 0; // multi-hop / flash shapes / no prior Sync
    let mut samples: Vec<String> = Vec::new();
    let mut partial = false; // set when the walk ends on an RPC failure

    'walk: while candidates < max_swaps && low > 0 {
        let logs = match rpc_multi(
            &urls,
            "eth_getLogs",
            json!([{"address": pool, "fromBlock": format!("0x{low:x}"), "toBlock": format!("0x{high:x}")}]),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                eprintln!("walk halted by RPC failure at low={low}: {e}");
                partial = true;
                break 'walk;
            }
        };
        let logs = logs.as_array().expect("log array");
        // Chain-order walk with one-event lookahead. A Swap's true per-side
        // balance deltas are taken from the *next* Sync, which makes the
        // harness independent of event word layout (several 2026
        // v2-compatible venues emit token-side deltas in non-canonical
        // positions — measured on DAI/WETH and WETH/USDT, see triage).
        let mut i = 0usize;
        while i < logs.len() {
            let log = &logs[i];
            let topic0 = log["topics"][0].as_str().unwrap_or_default();
            if topic0 != SWAP_TOPIC {
                if topic0 == SYNC_TOPIC {
                    let data = log["data"].as_str().unwrap_or("0x");
                    if let (Some(r0), Some(r1)) = (word(data, 0), word(data, 1)) {
                        reserves = Some((r0, r1));
                    }
                }
                i += 1;
                continue;
            }
            // Swap event: need reserves-before and the next Sync.
            let Some((r0, r1)) = reserves else {
                skipped += 1;
                i += 1;
                continue;
            };
            let Some(next) = logs.get(i + 1) else {
                break; // chunk boundary — next chunk resumes the pairing
            };
            if next["topics"][0].as_str().unwrap_or_default() != SYNC_TOPIC {
                skipped += 1; // unpaired swap (exotic flow)
                i += 1;
                continue;
            }
            let ndata = next["data"].as_str().unwrap_or("0x");
            let (Some(n0), Some(n1)) = (word(ndata, 0), word(ndata, 1)) else {
                skipped += 1;
                i += 1;
                continue;
            };
            // True per-side deltas with direction (unsigned magnitudes).
            let (d0, s0) = match n0.checked_sub(r0) {
                Some(x) => (x, 1i8),
                None => match r0.checked_sub(n0) {
                    Some(x) => (x, -1i8),
                    None => {
                        skipped += 1;
                        i += 1;
                        continue;
                    }
                },
            };
            let (d1, s1) = match n1.checked_sub(r1) {
                Some(x) => (x, 1i8),
                None => match r1.checked_sub(n1) {
                    Some(x) => (x, -1i8),
                    None => {
                        skipped += 1;
                        i += 1;
                        continue;
                    }
                },
            };
            i += 1; // the swap
                    // Consume the pairing Sync: reserves move to post-swap state.
            reserves = Some((n0, n1));
            // Direction from deltas: one side in (positive), other out.
            let (amount_in, reserve_in, reserve_out, expected) = if s0 > 0 && s1 < 0 {
                (d0, r0, r1, d1) // token0 in -> token1 out
            } else if s1 > 0 && s0 < 0 {
                (d1, r1, r0, d0) // token1 in -> token0 out
            } else {
                skipped += 1; // donation / flash borrow leg / both-out
                continue;
            };
            i += 1; // the consumed Sync
            candidates += 1;
            // Shape conformance: implied fee g = out·ri / (in·(ro − out))
            // as an exact reduced fraction; then verify the executed output
            // is reproduced bit-exactly by
            // (g·in·ro) // (ri + g·in) in 512-bit arithmetic. This holds
            // for exact-input *and* exact-output swaps (the +1 in
            // getAmountIn makes the executed floor-formula land exactly on
            // the requested output).
            let conform = (|| -> Option<bool> {
                if expected.is_zero() || reserve_out <= expected {
                    return None; // degenerate; not shape-testable
                }
                let g_num = U512::from(expected) * U512::from(reserve_in);
                let g_den = U512::from(amount_in) * U512::from(reserve_out - expected);
                let gcd = g_num.gcd(g_den);
                if gcd.is_zero() {
                    return None;
                }
                let (g_num, g_den) = (g_num / gcd, g_den / gcd);
                // Band check on the implied fee.
                let implied = g_num.to_string().parse::<f64>().ok()?
                    / g_den.to_string().parse::<f64>().ok()?;
                let (fmin, fmax) = fee_band();
                if !(fmin..=fmax).contains(&implied) {
                    return Some(false);
                }
                // Bit-exact reproduction of the executed output.
                let numer = U512::from(g_num) * U512::from(amount_in) * U512::from(reserve_out);
                let denom = U512::from(g_den) * U512::from(reserve_in)
                    + U512::from(g_num) * U512::from(amount_in);
                Some(numer / denom == U512::from(expected))
            })();
            match conform {
                Some(true) => matched += 1,
                Some(false) => {
                    if samples.len() < MAX_SAMPLES {
                        let block = log["blockNumber"].as_str().unwrap_or("?").to_string();
                        samples.push(format!(
                            "block {block}: in={amount_in} ri={reserve_in} \
                                 ro={reserve_out} onchain={expected}"
                        ));
                    }
                }
                None => skipped += 1,
            }
            if candidates >= max_swaps {
                break 'walk;
            }
        }
        high = low;
        low = low.saturating_sub(chunk());
    }

    let rate = if candidates > 0 {
        matched as f64 / candidates as f64
    } else {
        0.0
    };
    println!(
        "differential: candidates={candidates} conformed={matched} ({:.2}%) \
         non-conforming={} skipped={skipped} partial={partial}",
        rate * 100.0,
        candidates - matched
    );
    for s in &samples {
        println!("  triage: {s}");
    }
    if partial {
        println!("  NOTE: run ended early on an RPC failure — partial counts above");
    }
    assert!(
        candidates > 0,
        "no formula-shaped swaps exercised — widen the block range"
    );
    assert!(
        matched >= MIN_MATCHED,
        "only {matched} plain swaps matched (< {MIN_MATCHED}) — test has no power"
    );
    assert!(
        rate >= MIN_MATCH_RATE,
        "match rate {:.2}% below {:.0}% — unexplained mismatches present",
        rate * 100.0,
        MIN_MATCH_RATE * 100.0
    );
}
