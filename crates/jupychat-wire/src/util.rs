use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::{IMAGE_MAX_B64, IMAGE_MAX_N, TEXT_BUDGET};

pub fn leading_zero_bits(input: &[u8]) -> u32 {
    let digest = Sha256::digest(input);
    let mut n = 0u32;
    for byte in digest {
        if byte == 0 {
            n += 8;
        } else {
            n += byte.leading_zeros();
            break;
        }
    }
    n
}

pub fn verify_pow(nonce: &str, solution: &str, required_bits: u32) -> bool {
    if required_bits == 0 {
        return true;
    }
    let mut buf = Vec::with_capacity(nonce.len() + solution.len());
    buf.extend_from_slice(nonce.as_bytes());
    buf.extend_from_slice(solution.as_bytes());
    leading_zero_bits(&buf) >= required_bits
}

pub fn solve_pow(nonce: &str, required_bits: u32) -> String {
    if required_bits == 0 {
        return "0".to_string();
    }
    let mut i: u64 = 0;
    loop {
        let sol = radix36(i);
        if verify_pow(nonce, &sol, required_bits) {
            return sol;
        }
        i += 1;
    }
}

fn radix36(mut n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::with_capacity(14);
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    // Safe: DIGITS is pure ASCII
    String::from_utf8(out).expect("ascii")
}

pub fn sha256_bytes(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

pub fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn is_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_token(v: &str) -> bool {
    (16..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Truncate `text` at a valid UTF-8 boundary without exceeding `max_bytes`.
pub fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let omitted = text.len() - cut;
    format!(
        "{}\n…[truncated {} bytes; full output is in the notebook]",
        &text[..cut],
        omitted
    )
}

/// Clamp `wait_ms`: `0` returns `0` immediately; negative or NaN/inf uses `fallback_ms`.
pub fn clamp_wait(v: f64, fallback_ms: u64, max_ms: u64) -> u64 {
    if !v.is_finite() || v < 0.0 {
        return fallback_ms;
    }
    let ms = v as u64;
    ms.min(max_ms)
}

pub fn normalize_content(raw: Option<&[Value]>) -> Vec<Value> {
    let Some(items) = raw else {
        return vec![json!({ "type": "text", "text": "(no output)" })];
    };
    let mut out = Vec::new();
    let mut budget = TEXT_BUDGET;
    let mut images = 0usize;

    for item in items {
        let Some(block) = item.as_object() else {
            continue;
        };
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if budget == 0 {
                    continue;
                }
                let clipped = truncate_utf8(text, budget);
                let consumed = text.len().min(budget);
                budget = budget.saturating_sub(consumed);
                out.push(json!({ "type": "text", "text": clipped }));
            }
            "image" => {
                let data = block.get("data").and_then(Value::as_str).unwrap_or("");
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                if images >= IMAGE_MAX_N {
                    continue;
                }
                if data.len() > IMAGE_MAX_B64 {
                    out.push(json!({
                        "type": "text",
                        "text": "[image omitted: too large; see the notebook cell output]"
                    }));
                    continue;
                }
                images += 1;
                out.push(json!({
                    "type": "image",
                    "data": data,
                    "mimeType": mime,
                }));
            }
            "resource_link" => {
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or("");
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(uri);
                let mut entry = Map::new();
                entry.insert("type".into(), json!("resource_link"));
                entry.insert("uri".into(), json!(uri));
                entry.insert("name".into(), json!(name));
                if let Some(desc) = block.get("description").and_then(Value::as_str) {
                    entry.insert("description".into(), json!(desc));
                }
                out.push(Value::Object(entry));
            }
            _ => {}
        }
    }

    if out.is_empty() {
        out.push(json!({ "type": "text", "text": "(no output)" }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{HubToRunner, RunnerProfile, RunnerToHub};
    use crate::tools::{cli_tools, jupyter_tools};

    #[test]
    fn pow_solve_and_verify() {
        let nonce = "deadbeefcafebabe";
        let sol = solve_pow(nonce, 10);
        assert!(verify_pow(nonce, &sol, 10));
        assert!(!verify_pow(nonce, "wrong_unlikely", 24));
    }

    #[test]
    fn truncate_utf8_preserves_char_boundaries() {
        let s = "héllo 🌍 world";
        // Slice right in the middle of the 4-byte emoji
        let out = truncate_utf8(s, 8);
        assert!(out.starts_with("héllo "));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn clamp_wait_respects_zero() {
        assert_eq!(clamp_wait(0.0, 20_000, 120_000), 0);
        assert_eq!(clamp_wait(-5.0, 20_000, 120_000), 20_000);
        assert_eq!(clamp_wait(f64::NAN, 20_000, 120_000), 20_000);
        assert_eq!(clamp_wait(999_999.0, 20_000, 120_000), 120_000);
        assert_eq!(clamp_wait(500.0, 20_000, 120_000), 500);
    }

    #[test]
    fn id_and_token_validation() {
        assert!(is_id("s1_0123456789abcdef"));
        assert!(!is_id(""));
        assert!(!is_id("bad/id"));

        let tok_64 = "a".repeat(64);
        let tok_96 = "b".repeat(96);
        assert!(is_token(&tok_64));
        assert!(is_token(&tok_96));
        assert!(!is_token("short"));
        assert!(!is_token(&"x".repeat(129)));
    }

    #[test]
    fn schemas_have_expected_required_and_annotations() {
        let tools = jupyter_tools();
        let cell_run = tools.iter().find(|t| t.name == "cell_run").unwrap();
        assert_eq!(cell_run.input_schema["required"], json!(["cell_id"]));
        assert_eq!(
            cell_run.annotations.as_ref().unwrap()["destructiveHint"],
            json!(true)
        );
        assert_eq!(
            cell_run.annotations.as_ref().unwrap()["openWorldHint"],
            json!(true)
        );

        let file_write = tools.iter().find(|t| t.name == "file_write").unwrap();
        assert!(file_write
            .annotations
            .as_ref()
            .unwrap()
            .get("idempotentHint")
            .is_none());

        let cli_no_exec = cli_tools(false);
        assert!(!cli_no_exec.iter().any(|t| t.name == "exec"));
        let cli_with_exec = cli_tools(true);
        assert!(cli_with_exec.iter().any(|t| t.name == "exec"));
        assert!(cli_with_exec.iter().any(|t| t.name == "bash"));
    }

    #[test]
    fn wire_frame_roundtrip() {
        let auth = RunnerToHub::Auth {
            token: "tok_0123456789abcdef".into(),
            label: "tab".into(),
            profile: RunnerProfile::Jupyter,
            tools: vec![],
        };
        let raw = serde_json::to_string(&auth).unwrap();
        assert!(raw.contains("\"type\":\"auth\""));
        let back: RunnerToHub = serde_json::from_str(&raw).unwrap();
        match back {
            RunnerToHub::Auth { profile, .. } => assert_eq!(profile, RunnerProfile::Jupyter),
            _ => panic!("unexpected variant"),
        }

        let hello = HubToRunner::Hello {
            pair: true,
            pair_id: "s1_abc".into(),
        };
        let raw_hello = serde_json::to_string(&hello).unwrap();
        assert!(raw_hello.contains("\"type\":\"hello\""));
    }
}
