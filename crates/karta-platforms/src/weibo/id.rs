/// The status id (`bid`) of a numeric `mid`, or `None` when it is not numeric.
///
/// Each group of seven digits, counted from the end, becomes four base-62
/// characters; only the leading group is not padded.
pub(super) fn mid_to_id(mid: &str) -> Option<String> {
    if mid.is_empty() || !mid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let groups = mid.as_bytes().rchunks(7).rev();
    Some(
        groups
            .enumerate()
            .map(|(index, digits)| {
                let number = digits
                    .iter()
                    .fold(0, |number, digit| number * 10 + u64::from(digit - b'0'));
                let encoded = base62_encode(number);
                if index == 0 {
                    encoded
                } else {
                    format!("{encoded:0>4}")
                }
            })
            .collect(),
    )
}

fn base62_encode(mut num: u64) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

    if num == 0 {
        return "0".to_string();
    }

    let mut result = Vec::new();
    while num > 0 {
        result.push(ALPHABET[(num % 62) as usize] as char);
        num /= 62;
    }

    result.reverse();
    result.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mid_to_id_encodes_chunks() {
        // Each 7-digit chunk is encoded in base62, with every chunk except the
        // leading one left-padded to 4 chars.
        let cases = [
            ("3501756485200075", Some("z0JH2lOMb")),
            ("5000000000000001", Some("O00000001")),
            ("7", Some("7")),
            // Not a mid: nothing to convert, whatever the bytes are.
            ("", None),
            ("１２３", None),
            ("123456七", None),
            ("-1234567", None),
        ];

        for (mid, id) in cases {
            assert_eq!(mid_to_id(mid).as_deref(), id, "mid {mid}");
        }
    }
}
