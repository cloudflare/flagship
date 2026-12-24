//! 100% conformance parity tests against `spec/local-evaluation/cases.json`
//! and SHA-256 drift verification against `spec/local-evaluation/cases.sha256`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use cloudflare_flagship::eval::{
    EvalError, ValidatedSnapshot, Value, WireDefinitions, murmurhash3,
};
use serde::Deserialize;

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VectorSuite {
    version: u64,
    cases: Vec<EvalCase>,
    murmur: Vec<MurmurVector>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalCase {
    name: String,
    definitions: serde_json::Value,
    account_id: String,
    flag_key: String,
    context: serde_json::Map<String, serde_json::Value>,
    expected: serde_json::Value,
}

#[derive(Deserialize)]
struct MurmurVector {
    name: String,
    input: String,
    seed: u32,
    expected: u32,
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0_u32; 64];
    for (slot, chunk) in schedule.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
        *slot = u32::from_be_bytes(*chunk);
    }
    for idx in 16..64 {
        let w15 = schedule.get(idx - 15).copied().unwrap_or(0);
        let w2 = schedule.get(idx - 2).copied().unwrap_or(0);
        let w16 = schedule.get(idx - 16).copied().unwrap_or(0);
        let w7 = schedule.get(idx - 7).copied().unwrap_or(0);
        let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
        let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = w16.wrapping_add(s0).wrapping_add(w7).wrapping_add(s1);
        }
    }

    let [
        mut s0,
        mut s1,
        mut s2,
        mut s3,
        mut s4,
        mut s5,
        mut s6,
        mut s7,
    ] = *state;

    for (&round_k, &word) in SHA256_K.iter().zip(schedule.iter()) {
        let ep1 = s4.rotate_right(6) ^ s4.rotate_right(11) ^ s4.rotate_right(25);
        let ch = (s4 & s5) ^ ((!s4) & s6);
        let temp1 = s7
            .wrapping_add(ep1)
            .wrapping_add(ch)
            .wrapping_add(round_k)
            .wrapping_add(word);
        let ep0 = s0.rotate_right(2) ^ s0.rotate_right(13) ^ s0.rotate_right(22);
        let maj = (s0 & s1) ^ (s0 & s2) ^ (s1 & s2);
        let temp2 = ep0.wrapping_add(maj);

        s7 = s6;
        s6 = s5;
        s5 = s4;
        s4 = s3.wrapping_add(temp1);
        s3 = s2;
        s2 = s1;
        s1 = s0;
        s0 = temp1.wrapping_add(temp2);
    }

    for (dst, delta) in state.iter_mut().zip([s0, s1, s2, s3, s4, s5, s6, s7]) {
        *dst = dst.wrapping_add(delta);
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest used to verify fixture integrity with zero extra crates.
fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        sha256_compress(&mut state, block);
    }

    let mut hex = String::with_capacity(64);
    for word in state {
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

fn cases_json_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/eval/cases.json")
}

fn cases_sha256_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/local-evaluation/cases.sha256")
}

fn assert_random_case(
    case: &EvalCase,
    snapshot: &ValidatedSnapshot,
    btree_ctx: &BTreeMap<String, Value>,
    reasons: &[serde_json::Value],
) {
    for bucket in [0.0, 99.999] {
        for use_json_map in [false, true] {
            let calls = Cell::new(0_usize);
            let mut random = || {
                calls.set(calls.get() + 1);
                bucket
            };

            let outcome = if use_json_map {
                snapshot.evaluate_with_random(
                    &case.flag_key,
                    &case.context,
                    &case.account_id,
                    &mut random,
                )
            } else {
                snapshot.evaluate_with_random(
                    &case.flag_key,
                    btree_ctx,
                    &case.account_id,
                    &mut random,
                )
            };

            let Ok(outcome) = outcome else {
                assert!(
                    outcome.is_ok(),
                    "{}: unexpected error: {outcome:?}",
                    case.name
                );
                return;
            };
            assert!(
                reasons.iter().any(|r| r == outcome.reason.as_str()),
                "{}: reason {} not in {reasons:?}",
                case.name,
                outcome.reason.as_str()
            );
            assert_eq!(calls.get(), 1, "{}: expected 1 RNG call", case.name);
        }
    }
}

fn assert_deterministic_case(
    case: &EvalCase,
    snapshot: &ValidatedSnapshot,
    btree_ctx: &BTreeMap<String, Value>,
    expected_obj: &serde_json::Map<String, serde_json::Value>,
) {
    for use_json_map in [false, true] {
        let rng_calls = Cell::new(0_usize);
        let mut never = || {
            rng_calls.set(rng_calls.get() + 1);
            0.0
        };
        let result = if use_json_map {
            snapshot.evaluate_with_random(
                &case.flag_key,
                &case.context,
                &case.account_id,
                &mut never,
            )
        } else {
            snapshot.evaluate_with_random(&case.flag_key, btree_ctx, &case.account_id, &mut never)
        };
        assert_eq!(
            rng_calls.get(),
            0,
            "{}: deterministic case must not call RNG",
            case.name
        );

        if let Some(expected_error) = expected_obj
            .get("error")
            .and_then(serde_json::Value::as_str)
        {
            let Err(err) = result else {
                assert!(
                    result.is_err(),
                    "{}: expected error {expected_error}, got Ok",
                    case.name
                );
                return;
            };
            assert_eq!(err.code(), expected_error, "{}: error code", case.name);
            assert!(
                matches!(err, EvalError::ParseError { .. }),
                "{}: expected ParseError, got {err:?}",
                case.name
            );
            continue;
        }

        let Ok(outcome) = result else {
            assert!(
                result.is_ok(),
                "{}: unexpected error: {result:?}",
                case.name
            );
            return;
        };

        let expected_value = expected_obj
            .get("value")
            .cloned()
            .map(Value::from)
            .unwrap_or_default();
        let expected_variant = expected_obj
            .get("variant")
            .and_then(serde_json::Value::as_str);
        let expected_reason = expected_obj
            .get("reason")
            .and_then(serde_json::Value::as_str);
        let expected_metadata: BTreeMap<String, Value> = expected_obj
            .get("metadata")
            .and_then(serde_json::Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), Value::from(v.clone())))
                    .collect()
            })
            .unwrap_or_default();

        assert_eq!(outcome.value, expected_value, "{}: value", case.name);
        assert_eq!(
            outcome.variant.as_deref(),
            expected_variant,
            "{}: variant",
            case.name
        );
        assert_eq!(
            Some(outcome.reason.as_str()),
            expected_reason,
            "{}: reason",
            case.name
        );
        assert_eq!(
            *outcome.flag_metadata, expected_metadata,
            "{}: flag_metadata",
            case.name
        );
    }
}

#[test]
fn cases_json_matches_committed_sha256_checksum() {
    let cases_bytes = std::fs::read(cases_json_path()).expect("cases.json fixture must exist");
    let sha_file = std::fs::read_to_string(cases_sha256_path())
        .expect("cases.sha256 checksum file must exist");

    let expected_hex = sha_file
        .split_whitespace()
        .next()
        .expect("cases.sha256 must contain a hex digest");
    assert_eq!(
        expected_hex.len(),
        64,
        "SHA-256 digest must be 64 hex chars"
    );

    let actual_hex = sha256_hex(&cases_bytes);
    assert_eq!(
        actual_hex, expected_hex,
        "src/eval/cases.json drifted from cases.sha256"
    );
}

#[test]
fn matches_all_murmur_vectors_in_cases_json() {
    let raw = std::fs::read_to_string(cases_json_path()).expect("read cases.json");
    let suite: VectorSuite = serde_json::from_str(&raw).expect("parse cases.json");

    assert_eq!(suite.version, 1);
    assert!(!suite.murmur.is_empty());

    for vector in &suite.murmur {
        assert_eq!(
            murmurhash3(&vector.input, vector.seed),
            vector.expected,
            "murmur vector {} failed",
            vector.name
        );
    }
}

#[test]
fn passes_every_evaluation_case_in_cases_json_with_btree_and_json_map_contexts() {
    let raw = std::fs::read_to_string(cases_json_path()).expect("read cases.json");
    let suite: VectorSuite = serde_json::from_str(&raw).expect("parse cases.json");

    assert_eq!(suite.version, 1);
    assert!(!suite.cases.is_empty());

    for case in &suite.cases {
        let definitions_json = serde_json::to_string(&case.definitions).expect("encode defs");
        let wire = WireDefinitions::from_json_str(&definitions_json)
            .unwrap_or_else(|e| panic!("{}: wire parse failed: {e}", case.name));
        let snapshot = wire.compile();

        let btree_ctx: BTreeMap<String, Value> = case
            .context
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(v.clone())))
            .collect();

        let expected_obj = case
            .expected
            .as_object()
            .unwrap_or_else(|| panic!("{}: expected must be object", case.name));

        if let Some(reasons) = expected_obj
            .get("reasonOneOf")
            .and_then(serde_json::Value::as_array)
        {
            assert_random_case(case, &snapshot, &btree_ctx, reasons);
        } else {
            assert_deterministic_case(case, &snapshot, &btree_ctx, expected_obj);
        }
    }
}
