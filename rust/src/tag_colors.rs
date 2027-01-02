//! 标签颜色归一化（对应 api/tag_colors.py）。

use serde_json::Value;

pub const PALETTE: [i64; 12] = [
    0xFFF44336, 0xFF4CAF50, 0xFF2196F3, 0xFFFF9800, 0xFF9C27B0, 0xFF9E9E9E, 0xFF00BCD4, 0xFFCDDC39,
    0xFF009688, 0xFFF48FB1, 0xFF3F51B5, 0xFF795548,
];

/// Python int(value or 0)：失败返回 0。
pub fn to_int_or_zero(value: Option<&Value>) -> i64 {
    let Some(v) = value else { return 0 };
    match v {
        Value::Null => 0,
        Value::Bool(b) if *b => 1,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                u as i64
            } else {
                n.as_f64().map(|f| f.trunc() as i64).unwrap_or(0)
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return 0;
            }
            match t.parse::<i64>() {
                Ok(i) => i,
                Err(_) => match t.parse::<f64>() {
                    Ok(f) => f.trunc() as i64,
                    Err(_) => 0,
                },
            }
        }
        _ => 0,
    }
}

pub fn normalize_color(value: Option<&Value>, name: &str) -> i64 {
    let color = to_int_or_zero(value);
    if color >= 0x1000000 {
        return color & 0xFFFFFFFF;
    }
    if (0..PALETTE.len() as i64).contains(&color) {
        return PALETTE[color as usize];
    }
    let total: u64 = name.chars().map(|c| c as u64).sum();
    PALETTE[(total % PALETTE.len() as u64) as usize]
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn palette_index_maps_to_argb() {
        assert_eq!(normalize_color(Some(&json!(2)), "x"), PALETTE[2]);
        assert_eq!(normalize_color(Some(&json!("5")), "x"), PALETTE[5]);
    }

    #[test]
    fn full_argb_is_kept_and_hashed_otherwise() {
        assert_eq!(
            normalize_color(Some(&json!(0xFF123456u32)), "x"),
            0xFF123456
        );
        // 负数与 Python 一致：既不是 ARGB 也不是调色板下标，按标签名哈希取色。
        assert_eq!(
            normalize_color(Some(&json!(-1)), "x"),
            PALETTE[('x' as u64 % 12) as usize]
        );
        // 999 既不是 ARGB 也不是调色板下标 → 按标签名哈希取色（Python 同）。
        assert_eq!(
            normalize_color(Some(&json!(999)), "生产"),
            PALETTE[("生产".chars().map(|c| c as u64).sum::<u64>() % 12) as usize]
        );
        // 0 是合法的调色板下标，直接取第一个颜色。
        assert_eq!(normalize_color(None, "生产"), PALETTE[0]);
    }

    #[test]
    fn to_int_or_zero_matches_python() {
        assert_eq!(to_int_or_zero(Some(&json!(null))), 0);
        assert_eq!(to_int_or_zero(Some(&json!(true))), 1);
        assert_eq!(to_int_or_zero(Some(&json!(3.9))), 3);
        assert_eq!(to_int_or_zero(Some(&json!(" 7 "))), 7);
        assert_eq!(to_int_or_zero(Some(&json!("abc"))), 0);
        assert_eq!(to_int_or_zero(None), 0);
    }
}
