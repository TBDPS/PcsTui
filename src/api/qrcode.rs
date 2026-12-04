//! Pure-Rust QR code matrix encoder (ISO/IEC 18004 Byte mode, ECC Level L,
//! Versions 1..=10), PNG QR module sampler, and high-contrast terminal
//! half-block renderer.

use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;

/// Square boolean QR matrix (`true` = dark module, `false` = light module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub size: usize,
    pub modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, x: usize, y: usize) -> bool {
        if x >= self.size || y >= self.size {
            false
        } else {
            self.modules[y * self.size + x]
        }
    }

    /// Number of terminal character rows required when rendered with Unicode
    /// half-blocks (`▀`, `▄`, `█`, ` `) and a `quiet` module border on each side.
    pub fn terminal_rows(&self, quiet: usize) -> usize {
        (self.size + quiet * 2).div_ceil(2)
    }

    /// Number of terminal character columns required when rendered with
    /// half-blocks (1 column per module).
    pub fn terminal_cols(&self, quiet: usize) -> usize {
        self.size + quiet * 2
    }

    /// Render the QR code as plain UTF-8 lines of half-block characters
    /// (top/bottom pixel pairs packed per row), using high-contrast black-on-white
    /// semantics (`'█'` = both dark, `'▀'` = top dark, `'▄'` = bottom dark, `' '` = both light).
    pub fn render_half_block_rows(&self, quiet: usize) -> Vec<String> {
        let total = self.size + quiet * 2;
        let mut rows = Vec::with_capacity(total.div_ceil(2));
        let mut y = 0usize;
        while y < total {
            let mut line = String::with_capacity(total * 3);
            for x in 0..total {
                let top = self.module_with_quiet(x, y, quiet);
                let bottom = if y + 1 < total {
                    self.module_with_quiet(x, y + 1, quiet)
                } else {
                    false
                };
                let ch = match (top, bottom) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                };
                line.push(ch);
            }
            rows.push(line);
            y += 2;
        }
        rows
    }

    /// Render the QR code as an ANSI-colored high-contrast block string
    /// (black foreground on bright-white background) suitable for direct CLI stdout.
    pub fn render_ansi(&self, quiet: usize) -> String {
        let mut out = String::new();
        for row in self.render_half_block_rows(quiet) {
            // Black fg (30) + bright white bg (107) works reliably across both
            // 16-color SSH terminals and truecolor terminal emulators.
            out.push_str("\x1b[30;107m");
            out.push_str(&row);
            out.push_str("\x1b[0m\n");
        }
        out
    }

    fn module_with_quiet(&self, x: usize, y: usize, quiet: usize) -> bool {
        if x < quiet || y < quiet {
            return false;
        }
        self.get(x - quiet, y - quiet)
    }

    /// Encode UTF-8 text into a standard QR Code (Byte mode, ECC Level L, V1..=V10).
    pub fn encode_str(text: &str) -> Result<Self> {
        Self::encode_bytes(text.as_bytes())
    }

    /// Encode arbitrary bytes into a standard QR Code (Byte mode, ECC Level L, V1..=V10).
    pub fn encode_bytes(data: &[u8]) -> Result<Self> {
        let spec = select_version_l(data.len())?;
        let size = 17 + 4 * spec.version;

        // 1. Build data bit stream: mode (0100), char count (8 or 16 bits), payload, terminator, pad.
        let mut bits = BitBuf::new();
        bits.push(0b0100, 4);
        let count_bits = if spec.version <= 9 { 8 } else { 16 };
        bits.push(data.len() as u32, count_bits);
        for &byte in data {
            bits.push(byte as u32, 8);
        }
        let total_data_bits = spec.total_data_codewords() * 8;
        let terminator = (total_data_bits - bits.len()).min(4);
        bits.push(0, terminator);
        while bits.len() % 8 != 0 {
            bits.push(0, 1);
        }
        let mut data_codewords = bits.into_bytes();
        let pad_bytes = [0xEC_u8, 0x11_u8];
        let mut pad_idx = 0usize;
        while data_codewords.len() < spec.total_data_codewords() {
            data_codewords.push(pad_bytes[pad_idx & 1]);
            pad_idx += 1;
        }

        // 2. Split into RS blocks, compute EC codewords, and interleave.
        let codewords = interleave_with_ec(&data_codewords, &spec);

        // 3. Place function patterns on a clean grid.
        let mut base = vec![false; size * size];
        let mut is_func = vec![false; size * size];
        place_function_patterns(spec.version, size, &mut base, &mut is_func);

        // 4. Place data + EC bits in standard 2-column zig-zag order.
        place_data_bits(size, &codewords, &mut base, &is_func);

        // 5. Evaluate all 8 ISO mask patterns and pick the lowest penalty.
        let mut best_modules = Vec::new();
        let mut best_penalty = u32::MAX;
        for mask in 0..8u8 {
            let mut candidate = base.clone();
            apply_mask(size, mask, &mut candidate, &is_func);
            place_format_bits(size, mask, &mut candidate);
            if spec.version >= 7 {
                place_version_bits(spec.version, size, &mut candidate);
            }
            let penalty = penalty_score(size, &candidate);
            if penalty < best_penalty {
                best_penalty = penalty;
                best_modules = candidate;
            }
        }

        Ok(Self {
            size,
            modules: best_modules,
        })
    }

    /// Sample an axis-aligned QR matrix directly from a PNG image (such as the
    /// official QR PNG returned by `passport.baidu.com/v2/api/qrcode`).
    pub fn from_png_bytes(png: &[u8]) -> Result<Self> {
        let (width, height, dark_pixels) = decode_png_luminance_mask(png)?;
        if width < 21 || height < 21 {
            bail!("二维码图片尺寸过小: {width}x{height}");
        }

        let (mut min_x, mut min_y) = (width, height);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        for y in 0..height {
            for x in 0..width {
                if dark_pixels[y * width + x] {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if min_x >= max_x || min_y >= max_y {
            bail!("未在二维码图片中检测到黑色像素");
        }
        let bbox_w = max_x - min_x + 1;
        let bbox_h = max_y - min_y + 1;
        if bbox_w.abs_diff(bbox_h) > bbox_w.max(bbox_h) / 10 + 4 {
            bail!("二维码外框不是正方形: {bbox_w}x{bbox_h}");
        }

        // Measure the top border of the top-left 7x7 finder pattern.
        let mut run = 0usize;
        for x in min_x..=max_x {
            if dark_pixels[min_y * width + x] {
                run += 1;
            } else if run > 0 {
                break;
            }
        }
        if run < 7 {
            bail!("无法识别二维码定位图案宽度");
        }
        let module_px = run as f64 / 7.0;
        let raw_size = (bbox_w as f64 / module_px).round() as usize;
        // Snap to valid QR dimension `17 + 4*v` (21..=177).
        let version = raw_size.saturating_sub(17).div_ceil(4).clamp(1, 40);
        let candidate_sizes = [
            17 + 4 * version,
            17 + 4 * version.saturating_sub(1).max(1),
        ];

        for size in candidate_sizes {
            if !(21..=177).contains(&size) {
                continue;
            }
            let pitch_x = bbox_w as f64 / size as f64;
            let pitch_y = bbox_h as f64 / size as f64;
            let mut modules = vec![false; size * size];
            for my in 0..size {
                let py = (min_y as f64 + (my as f64 + 0.5) * pitch_y)
                    .floor()
                    .clamp(0.0, (height - 1) as f64) as usize;
                for mx in 0..size {
                    let px = (min_x as f64 + (mx as f64 + 0.5) * pitch_x)
                        .floor()
                        .clamp(0.0, (width - 1) as f64) as usize;
                    modules[my * size + mx] = dark_pixels[py * width + px];
                }
            }
            let matrix = Self { size, modules };
            if matrix.has_valid_finders() {
                return Ok(matrix);
            }
        }
        bail!("二维码 PNG 定位图案校验失败")
    }

    /// Check that all three 7x7 finder patterns (top-left, top-right, bottom-left)
    /// match the ISO/IEC 18004 finder signature.
    pub fn has_valid_finders(&self) -> bool {
        if self.size < 21 || (self.size - 17) % 4 != 0 {
            return false;
        }
        let origins = [(0, 0), (self.size - 7, 0), (0, self.size - 7)];
        for (ox, oy) in origins {
            for dy in 0..7 {
                for dx in 0..7 {
                    let expected = dy == 0
                        || dy == 6
                        || dx == 0
                        || dx == 6
                        || ((2..=4).contains(&dx) && (2..=4).contains(&dy));
                    if self.get(ox + dx, oy + dy) != expected {
                        return false;
                    }
                }
            }
        }
        true
    }
}

#[derive(Clone, Copy)]
struct VersionSpec {
    version: usize,
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
}

impl VersionSpec {
    const fn total_data_codewords(&self) -> usize {
        self.g1_blocks * self.g1_data + self.g2_blocks * self.g2_data
    }
}

const VERSIONS_L: [VersionSpec; 10] = [
    VersionSpec { version: 1, ec_per_block: 7, g1_blocks: 1, g1_data: 19, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 2, ec_per_block: 10, g1_blocks: 1, g1_data: 34, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 3, ec_per_block: 15, g1_blocks: 1, g1_data: 55, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 4, ec_per_block: 20, g1_blocks: 1, g1_data: 80, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 5, ec_per_block: 26, g1_blocks: 1, g1_data: 108, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 6, ec_per_block: 18, g1_blocks: 2, g1_data: 68, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 7, ec_per_block: 20, g1_blocks: 2, g1_data: 78, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 8, ec_per_block: 24, g1_blocks: 2, g1_data: 97, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 9, ec_per_block: 30, g1_blocks: 2, g1_data: 116, g2_blocks: 0, g2_data: 0 },
    VersionSpec { version: 10, ec_per_block: 18, g1_blocks: 2, g1_data: 68, g2_blocks: 2, g2_data: 69 },
];

fn select_version_l(byte_len: usize) -> Result<VersionSpec> {
    for spec in VERSIONS_L {
        let header_bits = if spec.version <= 9 { 4 + 8 } else { 4 + 16 };
        let capacity_bytes = (spec.total_data_codewords() * 8 - header_bits) / 8;
        if byte_len <= capacity_bytes {
            return Ok(spec);
        }
    }
    bail!("二维码内容过长（{byte_len} 字节），超过内置编码上限")
}

struct BitBuf {
    bits: Vec<bool>,
}

impl BitBuf {
    fn new() -> Self {
        Self { bits: Vec::new() }
    }

    fn len(&self) -> usize {
        self.bits.len()
    }

    fn push(&mut self, value: u32, count: usize) {
        for shift in (0..count).rev() {
            self.bits.push(((value >> shift) & 1) != 0);
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bits.len().div_ceil(8));
        for chunk in self.bits.chunks(8) {
            let mut byte = 0u8;
            for &bit in chunk {
                byte = (byte << 1) | u8::from(bit);
            }
            if chunk.len() < 8 {
                byte <<= 8 - chunk.len();
            }
            out.push(byte);
        }
        out
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    acc
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for i in 0..degree {
            poly[i] = gf_mul(poly[i], root);
            if i + 1 < degree {
                poly[i] ^= poly[i + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], ec_len: usize) -> Vec<u8> {
    let generator = rs_generator(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[ec_len - 1] = 0;
        for i in 0..ec_len {
            rem[i] ^= gf_mul(generator[i], factor);
        }
    }
    rem
}

fn interleave_with_ec(data: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let mut data_blocks: Vec<&[u8]> = Vec::new();
    let mut ec_blocks: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0usize;
    for _ in 0..spec.g1_blocks {
        let slice = &data[offset..offset + spec.g1_data];
        offset += spec.g1_data;
        ec_blocks.push(rs_remainder(slice, spec.ec_per_block));
        data_blocks.push(slice);
    }
    for _ in 0..spec.g2_blocks {
        let slice = &data[offset..offset + spec.g2_data];
        offset += spec.g2_data;
        ec_blocks.push(rs_remainder(slice, spec.ec_per_block));
        data_blocks.push(slice);
    }

    let max_data = spec.g1_data.max(spec.g2_data);
    let mut result = Vec::with_capacity(
        spec.total_data_codewords() + (spec.g1_blocks + spec.g2_blocks) * spec.ec_per_block,
    );
    for i in 0..max_data {
        for block in &data_blocks {
            if i < block.len() {
                result.push(block[i]);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for ec in &ec_blocks {
            result.push(ec[i]);
        }
    }
    result
}

fn alignment_centers(version: usize) -> &'static [usize] {
    match version {
        1 => &[],
        2 => &[6, 18],
        3 => &[6, 22],
        4 => &[6, 26],
        5 => &[6, 30],
        6 => &[6, 34],
        7 => &[6, 22, 38],
        8 => &[6, 24, 42],
        9 => &[6, 26, 46],
        10 => &[6, 28, 50],
        _ => &[],
    }
}

fn set_func(size: usize, modules: &mut [bool], is_func: &mut [bool], x: usize, y: usize, val: bool) {
    modules[y * size + x] = val;
    is_func[y * size + x] = true;
}

fn place_function_patterns(version: usize, size: usize, modules: &mut [bool], is_func: &mut [bool]) {
    // Timing patterns
    for i in 0..size {
        set_func(size, modules, is_func, 6, i, i % 2 == 0);
        set_func(size, modules, is_func, i, 6, i % 2 == 0);
    }

    // Three 7x7 finder patterns + 1-module separators
    for (ox, oy) in [(0isize, 0isize), (size as isize - 7, 0), (0, size as isize - 7)] {
        for dy in -1..=7isize {
            for dx in -1..=7isize {
                let x = ox + dx;
                let y = oy + dy;
                if x < 0 || y < 0 || x >= size as isize || y >= size as isize {
                    continue;
                }
                let dark = if !(0..=6).contains(&dx) || !(0..=6).contains(&dy) {
                    false
                } else {
                    dx == 0 || dx == 6 || dy == 0 || dy == 6 || ((2..=4).contains(&dx) && (2..=4).contains(&dy))
                };
                set_func(size, modules, is_func, x as usize, y as usize, dark);
            }
        }
    }

    // Alignment patterns
    let centers = alignment_centers(version);
    for &cy in centers {
        for &cx in centers {
            let overlaps_finder = (cx <= 8 && cy <= 8)
                || (cx >= size - 9 && cy <= 8)
                || (cx <= 8 && cy >= size - 9);
            if overlaps_finder {
                continue;
            }
            for dy in -2..=2isize {
                for dx in -2..=2isize {
                    let dist = dx.abs().max(dy.abs());
                    let dark = dist != 1;
                    set_func(
                        size,
                        modules,
                        is_func,
                        (cx as isize + dx) as usize,
                        (cy as isize + dy) as usize,
                        dark,
                    );
                }
            }
        }
    }

    // Reserve format info areas and dark module
    for i in 0..=8 {
        if i != 6 {
            is_func[8 * size + i] = true;
            is_func[i * size + 8] = true;
        }
    }
    for i in 0..8 {
        is_func[8 * size + (size - 1 - i)] = true;
    }
    for i in 0..7 {
        is_func[(size - 1 - i) * size + 8] = true;
    }
    set_func(size, modules, is_func, 8, size - 8, true);

    // Reserve version info areas for version >= 7
    if version >= 7 {
        for i in 0..6 {
            for j in 0..3 {
                is_func[i * size + (size - 11 + j)] = true;
                is_func[(size - 11 + j) * size + i] = true;
            }
        }
    }
}

fn place_data_bits(size: usize, codewords: &[u8], modules: &mut [bool], is_func: &[bool]) {
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut upward = true;
    let mut right = size as isize - 1;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2isize {
                let x = (right - dx) as usize;
                let idx = y * size + x;
                if !is_func[idx] {
                    let bit = if bit_idx < total_bits {
                        ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    modules[idx] = bit;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }
}

fn apply_mask(size: usize, mask: u8, modules: &mut [bool], is_func: &[bool]) {
    for y in 0..size {
        for x in 0..size {
            let idx = y * size + x;
            if is_func[idx] {
                continue;
            }
            let invert = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (y / 2 + x / 3) % 2 == 0,
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
                7 => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
                _ => false,
            };
            if invert {
                modules[idx] = !modules[idx];
            }
        }
    }
}

fn place_format_bits(size: usize, mask: u8, modules: &mut [bool]) {
    // ECC Level L = 0b01
    let data = (0b01_u32 << 3) | u32::from(mask & 7);
    let mut rem = data << 10;
    for bit in (0..5).rev() {
        if ((rem >> (bit + 10)) & 1) != 0 {
            rem ^= 0x537 << bit;
        }
    }
    let bits = ((data << 10) | rem) ^ 0x5412;

    // Top-left copy (bit 0 at (8, 0) .. bit 14 at (0, 8) per ISO)
    let coords_a: [(usize, usize); 15] = [
        (8, 0), (8, 1), (8, 2), (8, 3), (8, 4), (8, 5), (8, 7), (8, 8),
        (7, 8), (5, 8), (4, 8), (3, 8), (2, 8), (1, 8), (0, 8),
    ];
    for (i, &(x, y)) in coords_a.iter().enumerate() {
        modules[y * size + x] = ((bits >> i) & 1) != 0;
    }

    // Split copy (top-right + bottom-left)
    for i in 0..8 {
        modules[8 * size + (size - 1 - i)] = ((bits >> i) & 1) != 0;
    }
    for i in 8..15 {
        modules[(size - 15 + i) * size + 8] = ((bits >> i) & 1) != 0;
    }
}

fn place_version_bits(version: usize, size: usize, modules: &mut [bool]) {
    let data = version as u32;
    let mut rem = data << 12;
    for bit in (0..6).rev() {
        if ((rem >> (bit + 12)) & 1) != 0 {
            rem ^= 0x1F25 << bit;
        }
    }
    let bits = (data << 12) | rem;
    for i in 0..18 {
        let dark = ((bits >> i) & 1) != 0;
        let a = i / 3;
        let b = size - 11 + (i % 3);
        modules[a * size + b] = dark;
        modules[b * size + a] = dark;
    }
}

fn penalty_score(size: usize, modules: &[bool]) -> u32 {
    let mut score = 0u32;
    // N1: adjacent same-color runs in rows and columns
    for y in 0..size {
        let mut run_color = modules[y * size];
        let mut run_len = 1u32;
        for x in 1..size {
            let cur = modules[y * size + x];
            if cur == run_color {
                run_len += 1;
                if run_len == 5 {
                    score += 3;
                } else if run_len > 5 {
                    score += 1;
                }
            } else {
                run_color = cur;
                run_len = 1;
            }
        }
    }
    for x in 0..size {
        let mut run_color = modules[x];
        let mut run_len = 1u32;
        for y in 1..size {
            let cur = modules[y * size + x];
            if cur == run_color {
                run_len += 1;
                if run_len == 5 {
                    score += 3;
                } else if run_len > 5 {
                    score += 1;
                }
            } else {
                run_color = cur;
                run_len = 1;
            }
        }
    }
    // N2: 2x2 same-color blocks
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = modules[y * size + x];
            if c == modules[y * size + x + 1]
                && c == modules[(y + 1) * size + x]
                && c == modules[(y + 1) * size + x + 1]
            {
                score += 3;
            }
        }
    }
    // N4: dark/light balance
    let dark = modules.iter().filter(|&&m| m).count();
    let total = modules.len();
    let pct = (dark * 100) / total;
    let deviation = pct.abs_diff(50) / 5;
    score += (deviation as u32) * 10;
    score
}

/// Minimal non-interlaced PNG decoder returning `(width, height, dark_mask)`.
/// Supports grayscale (0), RGB (2), indexed PLTE (3), gray+alpha (4), RGBA (6)
/// at 1/2/4/8-bit depths.
fn decode_png_luminance_mask(png: &[u8]) -> Result<(usize, usize, Vec<bool>)> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 33 || png[..8] != SIG {
        bail!("不是有效的 PNG 图像");
    }
    let mut width = 0usize;
    let mut height = 0usize;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut palette: Vec<(u8, u8, u8)> = Vec::new();
    let mut idat = Vec::new();

    let mut pos = 8usize;
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let kind = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if data_end + 4 > png.len() {
            bail!("PNG 数据块截断");
        }
        let chunk = &png[data_start..data_end];
        match kind {
            b"IHDR" => {
                if chunk.len() < 13 {
                    bail!("PNG IHDR 块无效");
                }
                width = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
                height = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
                bit_depth = chunk[8];
                color_type = chunk[9];
                let interlace = chunk[12];
                if interlace != 0 {
                    bail!("暂不支持隔行扫描 PNG");
                }
                if width == 0 || height == 0 || width > 4096 || height > 4096 {
                    bail!("PNG 尺寸超出范围: {width}x{height}");
                }
            }
            b"PLTE" => {
                palette.clear();
                for rgb in chunk.chunks_exact(3) {
                    palette.push((rgb[0], rgb[1], rgb[2]));
                }
            }
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4;
    }

    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => bail!("不支持的 PNG 色彩类型: {color_type}"),
    };
    if !matches!(bit_depth, 1 | 2 | 4 | 8) {
        bail!("不支持的 PNG 位深: {bit_depth}");
    }
    let bits_per_pixel = channels * bit_depth as usize;
    let stride = (width * bits_per_pixel).div_ceil(8);
    let bpp_bytes = bits_per_pixel.div_ceil(8).max(1);

    let mut decoder = ZlibDecoder::new(idat.as_slice());
    let mut raw = Vec::with_capacity(height * (stride + 1));
    decoder
        .read_to_end(&mut raw)
        .context("解压 PNG IDAT 数据失败")?;
    if raw.len() < height * (stride + 1) {
        bail!("解压后的 PNG 扫描线数据不完整");
    }

    let mut prev = vec![0u8; stride];
    let mut cur = vec![0u8; stride];
    let mut dark = vec![false; width * height];

    for y in 0..height {
        let row_start = y * (stride + 1);
        let filter = raw[row_start];
        let src = &raw[row_start + 1..row_start + 1 + stride];
        for i in 0..stride {
            let a = if i >= bpp_bytes { cur[i - bpp_bytes] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp_bytes { prev[i - bpp_bytes] } else { 0 };
            cur[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(((a as u16 + b as u16) / 2) as u8),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                _ => bail!("不支持的 PNG 滤波类型: {filter}"),
            };
        }

        for x in 0..width {
            let luma: u8 = match (color_type, bit_depth) {
                (0, 8) => cur[x],
                (0, d) => {
                    let shift = 8 - d - ((x * d as usize) % 8) as u8;
                    let mask = (1u8 << d) - 1;
                    let val = (cur[(x * d as usize) / 8] >> shift) & mask;
                    ((val as u16 * 255) / mask as u16) as u8
                }
                (2, 8) => rgb_luma(cur[x * 3], cur[x * 3 + 1], cur[x * 3 + 2]),
                (3, d) => {
                    let idx = if d == 8 {
                        cur[x] as usize
                    } else {
                        let shift = 8 - d - ((x * d as usize) % 8) as u8;
                        let mask = (1u8 << d) - 1;
                        ((cur[(x * d as usize) / 8] >> shift) & mask) as usize
                    };
                    let (r, g, b) = palette.get(idx).copied().unwrap_or((255, 255, 255));
                    rgb_luma(r, g, b)
                }
                (4, 8) => {
                    let gray = cur[x * 2];
                    let alpha = cur[x * 2 + 1];
                    blend_white(gray, alpha)
                }
                (6, 8) => {
                    let l = rgb_luma(cur[x * 4], cur[x * 4 + 1], cur[x * 4 + 2]);
                    blend_white(l, cur[x * 4 + 3])
                }
                _ => 255,
            };
            dark[y * width + x] = luma < 128;
        }
        prev.copy_from_slice(&cur);
    }

    Ok((width, height, dark))
}

fn rgb_luma(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
}

fn blend_white(luma: u8, alpha: u8) -> u8 {
    let a = alpha as u16;
    ((luma as u16 * a + 255 * (255 - a)) / 255) as u8
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    fn encode_test_png(matrix: &QrMatrix, scale: usize, quiet: usize) -> Vec<u8> {
        let dim = (matrix.size + quiet * 2) * scale;
        let mut raw = Vec::with_capacity(dim * (dim + 1));
        for py in 0..dim {
            raw.push(0u8); // Filter: None
            for px in 0..dim {
                let mx = px / scale;
                let my = py / scale;
                let dark = if mx >= quiet
                    && my >= quiet
                    && mx < quiet + matrix.size
                    && my < quiet + matrix.size
                {
                    matrix.get(mx - quiet, my - quiet)
                } else {
                    false
                };
                raw.push(if dark { 0 } else { 255 });
            }
        }
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let write_chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc = crc32fast::Hasher::new();
            crc.update(kind);
            crc.update(data);
            out.extend_from_slice(&crc.finalize().to_be_bytes());
        };
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&(dim as u32).to_be_bytes());
        ihdr.extend_from_slice(&(dim as u32).to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale
        write_chunk(&mut png, b"IHDR", &ihdr);
        write_chunk(&mut png, b"IDAT", &compressed);
        write_chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn encodes_baidu_qr_url_with_valid_finders_and_half_blocks() {
        let url = "https://wappass.baidu.com/wp/?qrlogin=&sign=c2db7cc9133219a586606e9468decf3e";
        let qr = QrMatrix::encode_str(url).unwrap();
        assert_eq!(qr.size, 33); // Version 4 for 76 bytes at Level L
        assert!(qr.has_valid_finders());
        let rows = qr.render_half_block_rows(2);
        assert_eq!(rows.len(), qr.terminal_rows(2));
        assert_eq!(rows[0].chars().count(), qr.terminal_cols(2));
    }

    #[test]
    fn png_sampler_round_trips_qr_matrix_exactly() {
        let url = "https://wappass.baidu.com/wp/?qrlogin=&sign=0123456789abcdef0123456789abcdef";
        let expected = QrMatrix::encode_str(url).unwrap();
        let png = encode_test_png(&expected, 4, 2);
        let decoded = QrMatrix::from_png_bytes(&png).unwrap();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn supports_version_7_plus_with_version_info() {
        let long_url = format!("https://wappass.baidu.com/wp/?qrlogin=&sign={}", "a".repeat(120));
        let qr = QrMatrix::encode_str(&long_url).unwrap();
        assert!(qr.size >= 45);
        assert!(qr.has_valid_finders());
    }
}
