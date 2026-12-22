//! Tiny zero-heap runtime QR code encoder (ISO/IEC 18004).
//!
//! Supports Version 2-L (25×25, up to 32 bytes) and Version 3-L (29×29, up to
//! 53 bytes) in Byte mode with ECC-L. Both versions use a single Reed-Solomon
//! block and a single alignment pattern, keeping code size tiny and stack
//! usage around ~300 bytes with zero heap allocation.

/// Maximum side length supported (Version 3 = 29×29).
pub const MAX_QR_SIZE: usize = 29;
/// Bytes per packed 1-bit row (`ceil(29 / 8) = 4`).
pub const QR_STRIDE: usize = 4;
/// Packed bit buffer size (`29 * 4 = 116` bytes).
pub const QR_BITS_LEN: usize = MAX_QR_SIZE * QR_STRIDE;

const V2_SIZE: usize = 25;
const V2_DATA_CODEWORDS: usize = 34;
const V2_ECC_CODEWORDS: usize = 10;
const V2_MAX_BYTES: usize = 32;

const V3_SIZE: usize = 29;
const V3_DATA_CODEWORDS: usize = 55;
const V3_ECC_CODEWORDS: usize = 15;
const V3_MAX_BYTES: usize = 53;

const MAX_CODEWORDS: usize = V3_DATA_CODEWORDS + V3_ECC_CODEWORDS; // 70

/// Packed 1-bit QR matrix (MSB first per row, `1` = dark module).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QrCode {
    size: u8,
    bits: [u8; QR_BITS_LEN],
}

impl QrCode {
    /// Side length in modules (`25` for Version 2, `29` for Version 3).
    pub const fn size(&self) -> usize {
        self.size as usize
    }

    /// Bytes per packed row (always [`QR_STRIDE`]).
    pub const fn stride(&self) -> usize {
        QR_STRIDE
    }

    /// Packed 1-bit rows (`size * stride` active bytes, MSB first, 1 = dark).
    pub fn bits(&self) -> &[u8] {
        &self.bits[..self.size() * QR_STRIDE]
    }

    /// Read a single module (`true` = dark). Out-of-bounds returns `false`.
    pub fn module(&self, row: usize, col: usize) -> bool {
        if row >= self.size() || col >= self.size() {
            return false;
        }
        (self.bits[row * QR_STRIDE + col / 8] & (0x80 >> (col % 8))) != 0
    }

    /// Encode `payload` in Byte mode with ECC-L.
    ///
    /// Automatically chooses Version 2-L (25×25) for `<= 32` bytes and
    /// Version 3-L (29×29) for `33..=53` bytes. Returns `None` if `payload`
    /// exceeds 53 bytes.
    pub fn encode(payload: &[u8]) -> Option<Self> {
        let (size, data_cw, ecc_cw) = if payload.len() <= V2_MAX_BYTES {
            (V2_SIZE, V2_DATA_CODEWORDS, V2_ECC_CODEWORDS)
        } else if payload.len() <= V3_MAX_BYTES {
            (V3_SIZE, V3_DATA_CODEWORDS, V3_ECC_CODEWORDS)
        } else {
            return None;
        };

        let mut codewords = [0u8; MAX_CODEWORDS];
        let (data_slice, ecc_tail) = codewords.split_at_mut(data_cw);
        encode_data_codewords(payload, data_slice);
        compute_reed_solomon(data_slice, ecc_cw, &mut ecc_tail[..ecc_cw]);

        let mut qr = Self {
            size: size as u8,
            bits: [0u8; QR_BITS_LEN],
        };
        let mut func_mask = [0u8; QR_BITS_LEN];

        place_function_patterns(&mut qr.bits, &mut func_mask, size);
        place_data_bits(
            &mut qr.bits,
            &func_mask,
            size,
            &codewords[..data_cw + ecc_cw],
        );

        let best_mask = choose_best_mask(&mut qr.bits, &func_mask, size);
        apply_mask(&mut qr.bits, &func_mask, size, best_mask);
        write_format_info(&mut qr.bits, size, best_mask);

        Some(qr)
    }
}

fn set_bit(buf: &mut [u8; QR_BITS_LEN], row: usize, col: usize, value: bool) {
    let idx = row * QR_STRIDE + col / 8;
    let mask = 0x80u8 >> (col % 8);
    if value {
        buf[idx] |= mask;
    } else {
        buf[idx] &= !mask;
    }
}

fn get_bit(buf: &[u8; QR_BITS_LEN], row: usize, col: usize) -> bool {
    (buf[row * QR_STRIDE + col / 8] & (0x80u8 >> (col % 8))) != 0
}

fn toggle_bit(buf: &mut [u8; QR_BITS_LEN], row: usize, col: usize) {
    buf[row * QR_STRIDE + col / 8] ^= 0x80u8 >> (col % 8);
}

fn encode_data_codewords(payload: &[u8], out: &mut [u8]) {
    let mut bit_pos = 0usize;
    let mut push_bits = |val: u32, count: usize| {
        for shift in (0..count).rev() {
            let bit = ((val >> shift) & 1) as u8;
            if bit != 0 {
                out[bit_pos / 8] |= 0x80 >> (bit_pos % 8);
            }
            bit_pos += 1;
        }
    };

    // Mode indicator: Byte (0100), 8-bit character count (V1-V9).
    push_bits(0b0100, 4);
    push_bits(payload.len() as u32, 8);
    for &byte in payload {
        push_bits(u32::from(byte), 8);
    }

    // Terminator (up to 4 zero bits) + zero-pad to next byte boundary.
    let capacity_bits = out.len() * 8;
    let term = (capacity_bits - bit_pos).min(4);
    bit_pos += term;
    let byte_aligned = (bit_pos + 7) & !7;
    let mut byte_idx = byte_aligned / 8;
    let mut pad_idx = 0usize;
    while byte_idx < out.len() {
        out[byte_idx] = if pad_idx.is_multiple_of(2) {
            0xEC
        } else {
            0x11
        };
        byte_idx += 1;
        pad_idx += 1;
    }
}

/// GF(256) multiplication modulo `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            acc ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    acc
}

/// Compute `ecc_len` Reed-Solomon error-correction bytes for `data`.
fn compute_reed_solomon(data: &[u8], ecc_len: usize, ecc_out: &mut [u8]) {
    // Generator polynomial g(x) = prod_{i=0}^{ecc_len-1} (x - alpha^i),
    // stored without its leading monic x^ecc_len term: gen[0] is x^(ecc_len-1).
    let mut gen = [0u8; V3_ECC_CODEWORDS];
    gen[ecc_len - 1] = 1;
    let mut root = 1u8;
    for _ in 0..ecc_len {
        for j in 0..ecc_len {
            let mut next = gf_mul(gen[j], root);
            if j + 1 < ecc_len {
                next ^= gen[j + 1];
            }
            gen[j] = next;
        }
        root = gf_mul(root, 2);
    }

    ecc_out.fill(0);
    for &byte in data {
        let factor = byte ^ ecc_out[0];
        for j in 0..ecc_len - 1 {
            ecc_out[j] = ecc_out[j + 1] ^ gf_mul(gen[j], factor);
        }
        ecc_out[ecc_len - 1] = gf_mul(gen[ecc_len - 1], factor);
    }
}

fn set_func(
    bits: &mut [u8; QR_BITS_LEN],
    mask: &mut [u8; QR_BITS_LEN],
    row: usize,
    col: usize,
    dark: bool,
) {
    set_bit(bits, row, col, dark);
    set_bit(mask, row, col, true);
}

fn draw_finder(
    bits: &mut [u8; QR_BITS_LEN],
    mask: &mut [u8; QR_BITS_LEN],
    size: usize,
    top: isize,
    left: isize,
) {
    for dr in -1..=7isize {
        for dc in -1..=7isize {
            let r = top + dr;
            let c = left + dc;
            if r < 0 || c < 0 || r >= size as isize || c >= size as isize {
                continue;
            }
            let dark = (0..=6).contains(&dr)
                && (0..=6).contains(&dc)
                && (dr == 0
                    || dr == 6
                    || dc == 0
                    || dc == 6
                    || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
            set_func(bits, mask, r as usize, c as usize, dark);
        }
    }
}

fn draw_alignment(
    bits: &mut [u8; QR_BITS_LEN],
    mask: &mut [u8; QR_BITS_LEN],
    center_r: usize,
    center_c: usize,
) {
    for dr in -2..=2isize {
        for dc in -2..=2isize {
            let dist = dr.abs().max(dc.abs());
            let dark = dist == 0 || dist == 2;
            set_func(
                bits,
                mask,
                (center_r as isize + dr) as usize,
                (center_c as isize + dc) as usize,
                dark,
            );
        }
    }
}

fn place_function_patterns(
    bits: &mut [u8; QR_BITS_LEN],
    mask: &mut [u8; QR_BITS_LEN],
    size: usize,
) {
    // Three 7×7 finder patterns + separators.
    draw_finder(bits, mask, size, 0, 0);
    draw_finder(bits, mask, size, 0, (size - 7) as isize);
    draw_finder(bits, mask, size, (size - 7) as isize, 0);

    // Timing patterns along row 6 and col 6.
    for i in 8..size - 8 {
        let dark = i.is_multiple_of(2);
        set_func(bits, mask, 6, i, dark);
        set_func(bits, mask, i, 6, dark);
    }

    // Single alignment pattern at (size - 7, size - 7) for both V2 and V3.
    draw_alignment(bits, mask, size - 7, size - 7);

    // Fixed dark module at (size - 8, 8).
    set_func(bits, mask, size - 8, 8, true);

    // Reserve format information areas (values written after masking).
    for i in 0..9 {
        if i != 6 {
            set_func(bits, mask, 8, i, false);
            set_func(bits, mask, i, 8, false);
        }
    }
    for i in 0..8 {
        set_func(bits, mask, 8, size - 1 - i, false);
    }
    for i in 0..7 {
        set_func(bits, mask, size - 1 - i, 8, false);
    }
}

fn place_data_bits(
    bits: &mut [u8; QR_BITS_LEN],
    func_mask: &[u8; QR_BITS_LEN],
    size: usize,
    codewords: &[u8],
) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut upward = true;
    let mut col = size as isize - 1;

    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..size {
            let row = if upward { size - 1 - step } else { step };
            for dx in 0..2isize {
                let c = (col - dx) as usize;
                if !get_bit(func_mask, row, c) {
                    let dark = if bit_idx < total_bits {
                        (codewords[bit_idx / 8] & (0x80 >> (bit_idx % 8))) != 0
                    } else {
                        false
                    };
                    set_bit(bits, row, c, dark);
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        col -= 2;
    }
}

fn mask_condition(mask_id: u8, r: usize, c: usize) -> bool {
    match mask_id {
        0 => (r + c).is_multiple_of(2),
        1 => r.is_multiple_of(2),
        2 => c.is_multiple_of(3),
        3 => (r + c).is_multiple_of(3),
        4 => (r / 2 + c / 3).is_multiple_of(2),
        5 => (r * c) % 2 + (r * c) % 3 == 0,
        6 => ((r * c) % 2 + (r * c) % 3).is_multiple_of(2),
        _ => ((r + c) % 2 + (r * c) % 3).is_multiple_of(2),
    }
}

fn apply_mask(
    bits: &mut [u8; QR_BITS_LEN],
    func_mask: &[u8; QR_BITS_LEN],
    size: usize,
    mask_id: u8,
) {
    for r in 0..size {
        for c in 0..size {
            if !get_bit(func_mask, r, c) && mask_condition(mask_id, r, c) {
                toggle_bit(bits, r, c);
            }
        }
    }
}

/// 15-bit format information for ECC-L (`01`) and `mask_id` (`0..8`),
/// BCH(15, 5) encoded and XORed with `0x5412`.
fn format_bits_ecc_l(mask_id: u8) -> u16 {
    let data = (0b01u16 << 3) | u16::from(mask_id & 7);
    let mut rem = data << 10;
    for bit in (10..15).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn write_format_info(bits: &mut [u8; QR_BITS_LEN], size: usize, mask_id: u8) {
    let fmt = format_bits_ecc_l(mask_id);
    // Bit 14 is MSB, bit 0 is LSB.
    let bit = |i: usize| ((fmt >> i) & 1) != 0;

    // Copy 1: around top-left finder (bits 14..=0).
    for i in 0..6 {
        set_bit(bits, 8, i, bit(14 - i));
    }
    set_bit(bits, 8, 7, bit(8));
    set_bit(bits, 8, 8, bit(7));
    set_bit(bits, 7, 8, bit(6));
    for i in 0..6 {
        set_bit(bits, 5 - i, 8, bit(5 - i));
    }

    // Copy 2: bottom-left vertical (bits 14..=8) + top-right horizontal (bits 7..=0).
    for i in 0..7 {
        set_bit(bits, size - 1 - i, 8, bit(14 - i));
    }
    for i in 0..8 {
        set_bit(bits, 8, size - 8 + i, bit(7 - i));
    }
}

fn choose_best_mask(
    bits: &mut [u8; QR_BITS_LEN],
    func_mask: &[u8; QR_BITS_LEN],
    size: usize,
) -> u8 {
    let mut best_mask = 0u8;
    let mut best_score = u32::MAX;
    for mask_id in 0..8u8 {
        apply_mask(bits, func_mask, size, mask_id);
        write_format_info(bits, size, mask_id);
        let score = penalty_score(bits, size);
        // Undo mask (XOR is self-inverse).
        apply_mask(bits, func_mask, size, mask_id);
        if score < best_score {
            best_score = score;
            best_mask = mask_id;
        }
    }
    best_mask
}

/// ISO/IEC 18004 §7.8.3.1 penalty score (Rules 1–4).
fn penalty_score(bits: &[u8; QR_BITS_LEN], size: usize) -> u32 {
    let mut score = 0u32;

    // Rule 1 (adjacent same-color runs >= 5) + Rule 3 (finder-like 1:1:3:1:1 patterns).
    for r in 0..size {
        let mut run_color = get_bit(bits, r, 0);
        let mut run_len = 1u32;
        let mut hist = 0u16;
        for c in 0..size {
            let color = get_bit(bits, r, c);
            if c > 0 {
                if color == run_color {
                    run_len += 1;
                } else {
                    if run_len >= 5 {
                        score += 3 + (run_len - 5);
                    }
                    run_color = color;
                    run_len = 1;
                }
            }
            hist = ((hist << 1) | u16::from(color)) & 0x07FF;
            if c >= 10 && (hist == 0b10111010000 || hist == 0b00001011101) {
                score += 40;
            }
        }
        if run_len >= 5 {
            score += 3 + (run_len - 5);
        }
    }

    for c in 0..size {
        let mut run_color = get_bit(bits, 0, c);
        let mut run_len = 1u32;
        let mut hist = 0u16;
        for r in 0..size {
            let color = get_bit(bits, r, c);
            if r > 0 {
                if color == run_color {
                    run_len += 1;
                } else {
                    if run_len >= 5 {
                        score += 3 + (run_len - 5);
                    }
                    run_color = color;
                    run_len = 1;
                }
            }
            hist = ((hist << 1) | u16::from(color)) & 0x07FF;
            if r >= 10 && (hist == 0b10111010000 || hist == 0b00001011101) {
                score += 40;
            }
        }
        if run_len >= 5 {
            score += 3 + (run_len - 5);
        }
    }

    // Rule 2 (2×2 same-color blocks) + Rule 4 (dark/light balance).
    let mut dark_count = 0usize;
    for r in 0..size {
        for c in 0..size {
            let color = get_bit(bits, r, c);
            if color {
                dark_count += 1;
            }
            if r + 1 < size
                && c + 1 < size
                && color == get_bit(bits, r, c + 1)
                && color == get_bit(bits, r + 1, c)
                && color == get_bit(bits, r + 1, c + 1)
            {
                score += 3;
            }
        }
    }

    let total = size * size;
    let diff = (dark_count * 20).abs_diff(total * 10);
    let k = diff / total;
    score += (k as u32) * 10;
    score
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// Independent decoder that verifies format BCH (both copies match),
    /// extracts codewords via unmasked zig-zag scan, validates every
    /// Reed-Solomon syndrome is 0, and decodes the Byte-mode payload.
    fn decode_and_verify(qr: &QrCode) -> std::vec::Vec<u8> {
        let size = qr.size();
        assert!(size == 25 || size == 29);

        // Verify timing patterns and fixed dark module.
        for i in 8..size - 8 {
            assert_eq!(qr.module(6, i), i % 2 == 0, "horizontal timing at {i}");
            assert_eq!(qr.module(i, 6), i % 2 == 0, "vertical timing at {i}");
        }
        assert!(qr.module(size - 8, 8), "dark module must be dark");

        // Verify both format-info copies match and decode to valid ECC-L.
        let mut fmt1 = 0u16;
        for i in 0..6 {
            fmt1 = (fmt1 << 1) | u16::from(qr.module(8, i));
        }
        fmt1 = (fmt1 << 1) | u16::from(qr.module(8, 7));
        fmt1 = (fmt1 << 1) | u16::from(qr.module(8, 8));
        fmt1 = (fmt1 << 1) | u16::from(qr.module(7, 8));
        for i in (0..6).rev() {
            fmt1 = (fmt1 << 1) | u16::from(qr.module(i, 8));
        }

        let mut fmt2 = 0u16;
        for i in 0..7 {
            fmt2 = (fmt2 << 1) | u16::from(qr.module(size - 1 - i, 8));
        }
        for i in 0..8 {
            fmt2 = (fmt2 << 1) | u16::from(qr.module(8, size - 8 + i));
        }
        assert_eq!(fmt1, fmt2, "format info copies differ");

        let unmasked_fmt = fmt1 ^ 0x5412;
        // Verify BCH(15,5) remainder is 0.
        let mut rem = unmasked_fmt;
        for bit in (10..15).rev() {
            if (rem & (1 << bit)) != 0 {
                rem ^= 0x537 << (bit - 10);
            }
        }
        assert_eq!(rem, 0, "format BCH check failed");
        let ecc_bits = (unmasked_fmt >> 13) & 0b11;
        assert_eq!(ecc_bits, 0b01, "expected ECC-L (01)");
        let mask_id = ((unmasked_fmt >> 10) & 0b111) as u8;

        // Reconstruct function-module mask and read unmasked codewords.
        let mut dummy = [0u8; QR_BITS_LEN];
        let mut func_mask = [0u8; QR_BITS_LEN];
        place_function_patterns(&mut dummy, &mut func_mask, size);

        let (data_cw, ecc_cw) = if size == 25 {
            (V2_DATA_CODEWORDS, V2_ECC_CODEWORDS)
        } else {
            (V3_DATA_CODEWORDS, V3_ECC_CODEWORDS)
        };
        let total_cw = data_cw + ecc_cw;
        let mut codewords = std::vec![0u8; total_cw];
        let mut bit_idx = 0usize;
        let mut upward = true;
        let mut col = size as isize - 1;

        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            for step in 0..size {
                let row = if upward { size - 1 - step } else { step };
                for dx in 0..2isize {
                    let c = (col - dx) as usize;
                    if !get_bit(&func_mask, row, c) && bit_idx < total_cw * 8 {
                        let bit = qr.module(row, c) ^ mask_condition(mask_id, row, c);
                        if bit {
                            codewords[bit_idx / 8] |= 0x80 >> (bit_idx % 8);
                        }
                        bit_idx += 1;
                    }
                }
            }
            upward = !upward;
            col -= 2;
        }

        // Verify all Reed-Solomon syndromes S_i = C(alpha^i) == 0 for i = 0..ecc_cw.
        let mut alpha_pow = 1u8;
        for i in 0..ecc_cw {
            let mut eval = 0u8;
            for &cw in &codewords {
                eval = gf_mul(eval, alpha_pow) ^ cw;
            }
            assert_eq!(eval, 0, "RS syndrome {i} non-zero");
            alpha_pow = gf_mul(alpha_pow, 2);
        }

        // Decode Byte-mode payload from data codewords.
        let read_bits = |start: usize, len: usize| -> u32 {
            let mut val = 0u32;
            for k in 0..len {
                let pos = start + k;
                let b = (codewords[pos / 8] >> (7 - (pos % 8))) & 1;
                val = (val << 1) | u32::from(b);
            }
            val
        };
        assert_eq!(read_bits(0, 4), 0b0100, "expected Byte mode");
        let len = read_bits(4, 8) as usize;
        let mut payload = std::vec::Vec::with_capacity(len);
        for i in 0..len {
            payload.push(read_bits(12 + i * 8, 8) as u8);
        }
        payload
    }

    #[test]
    fn encodes_and_roundtrips_shelf_urls_in_v2() {
        for url in [
            "http://192.168.1.23/",
            "http://192.168.255.255/",
            "http://10.0.0.1/",
            "http://marigold.local/",
            "WIFI:T:nopass;S:XTEINK-X4;;",
            "WIFI:T:nopass;S:XTEINK-X3;;",
        ] {
            let qr = QrCode::encode(url.as_bytes()).expect("fits V2-L");
            assert_eq!(qr.size(), 25, "expected V2 (25x25) for {url}");
            assert_eq!(qr.bits().len(), 25 * QR_STRIDE);
            assert_eq!(decode_and_verify(&qr), url.as_bytes());
        }
    }

    #[test]
    fn encodes_and_roundtrips_longer_payloads_in_v3() {
        let payload = b"http://marigold.local/?shelf=wireless-v2&ok=1";
        assert!(payload.len() > V2_MAX_BYTES && payload.len() <= V3_MAX_BYTES);
        let qr = QrCode::encode(payload).expect("fits V3-L");
        assert_eq!(qr.size(), 29);
        assert_eq!(qr.bits().len(), 29 * QR_STRIDE);
        assert_eq!(decode_and_verify(&qr), payload);

        let max_v3 = [b'A'; V3_MAX_BYTES];
        let qr_max = QrCode::encode(&max_v3).expect("53 bytes fits V3-L");
        assert_eq!(qr_max.size(), 29);
        assert_eq!(decode_and_verify(&qr_max), max_v3);
    }

    #[test]
    fn rejects_payload_exceeding_v3_capacity() {
        let too_long = [b'x'; V3_MAX_BYTES + 1];
        assert_eq!(QrCode::encode(&too_long), None);
    }

    #[test]
    fn matches_known_format_info_vectors() {
        // ISO/IEC 18004 Annex C Table C.1: ECC-L masks 0..=7.
        let expected = [
            0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
        ];
        for (mask, want) in expected.into_iter().enumerate() {
            assert_eq!(format_bits_ecc_l(mask as u8), want);
        }
    }
}
