//! Endereçamento "swizzled" da memória local do GS (4 MiB).
//!
//! A memória é dividida em páginas de 8 KiB, blocos de 256 bytes e colunas de 64 bytes; cada
//! formato de pixel espalha os pixels de um retângulo de jeito diferente. As tabelas seguem o
//! layout do hardware para que dados escritos num formato e lidos em outro (por exemplo uma CLUT
//! enviada como PSMCT32) caiam no mesmo lugar.

/// Formatos de pixel do GS.
pub const PSMCT32: u32 = 0x00;
pub const PSMCT24: u32 = 0x01;
pub const PSMCT16: u32 = 0x02;
pub const PSMCT16S: u32 = 0x0A;
pub const PSMT8: u32 = 0x13;
pub const PSMT4: u32 = 0x14;
pub const PSMT8H: u32 = 0x1B;
pub const PSMT4HL: u32 = 0x24;
pub const PSMT4HH: u32 = 0x2C;
pub const PSMZ32: u32 = 0x30;
pub const PSMZ24: u32 = 0x31;
pub const PSMZ16: u32 = 0x32;
pub const PSMZ16S: u32 = 0x3A;

/// Blocos por memória (4 MiB / 256 B).
const BLOCKS: u32 = 16384;

const BLOCK32: [[u32; 8]; 4] = [
    [0, 1, 4, 5, 16, 17, 20, 21],
    [2, 3, 6, 7, 18, 19, 22, 23],
    [8, 9, 12, 13, 24, 25, 28, 29],
    [10, 11, 14, 15, 26, 27, 30, 31],
];

const BLOCK16: [[u32; 4]; 8] = [
    [0, 2, 8, 10],
    [1, 3, 9, 11],
    [4, 6, 12, 14],
    [5, 7, 13, 15],
    [16, 18, 24, 26],
    [17, 19, 25, 27],
    [20, 22, 28, 30],
    [21, 23, 29, 31],
];

const COLUMN32: [[u32; 8]; 2] = [[0, 1, 4, 5, 8, 9, 12, 13], [2, 3, 6, 7, 10, 11, 14, 15]];

const COLUMN16: [[u32; 16]; 2] = [
    [0, 2, 8, 10, 16, 18, 24, 26, 1, 3, 9, 11, 17, 19, 25, 27],
    [4, 6, 12, 14, 20, 22, 28, 30, 5, 7, 13, 15, 21, 23, 29, 31],
];

/// Primeira coluna (4 linhas) de um bloco PSMT8, em bytes; as colunas ímpares trocam as metades.
const COLUMN8: [[u32; 16]; 4] = [
    [0, 4, 16, 20, 32, 36, 48, 52, 2, 6, 18, 22, 34, 38, 50, 54],
    [
        8, 12, 24, 28, 40, 44, 56, 60, 10, 14, 26, 30, 42, 46, 58, 62,
    ],
    [33, 37, 49, 53, 1, 5, 17, 21, 35, 39, 51, 55, 3, 7, 19, 23],
    [
        41, 45, 57, 61, 9, 13, 25, 29, 43, 47, 59, 63, 11, 15, 27, 31,
    ],
];

/// Primeira coluna (4 linhas) de um bloco PSMT4, em nibbles.
const COLUMN4: [[u32; 32]; 4] = [
    [
        0, 8, 32, 40, 64, 72, 96, 104, 2, 10, 34, 42, 66, 74, 98, 106, 4, 12, 36, 44, 68, 76, 100,
        108, 6, 14, 38, 46, 70, 78, 102, 110,
    ],
    [
        16, 24, 48, 56, 80, 88, 112, 120, 18, 26, 50, 58, 82, 90, 114, 122, 20, 28, 52, 60, 84, 92,
        116, 124, 22, 30, 54, 62, 86, 94, 118, 126,
    ],
    [
        65, 73, 97, 105, 1, 9, 33, 41, 67, 75, 99, 107, 3, 11, 35, 43, 69, 77, 101, 109, 5, 13, 37,
        45, 71, 79, 103, 111, 7, 15, 39, 47,
    ],
    [
        81, 89, 113, 121, 17, 25, 49, 57, 83, 91, 115, 123, 19, 27, 51, 59, 85, 93, 117, 125, 21,
        29, 53, 61, 87, 95, 119, 127, 23, 31, 55, 63,
    ],
];

/// Endereço em palavras de 32 bits (PSMCT32/24, PSMZ32/24 e os formatos "H").
#[inline]
pub fn addr32(bp: u32, bw: u32, x: u32, y: u32) -> usize {
    let block = bp
        + (y & !31) * bw
        + ((x >> 1) & !31)
        + BLOCK32[((y >> 3) & 3) as usize][((x >> 3) & 7) as usize];
    let col = ((y & 7) >> 1) * 16 + COLUMN32[(y & 1) as usize][(x & 7) as usize];
    (((block % BLOCKS) << 6) + col) as usize
}

/// Endereço em meias-palavras (PSMCT16/16S, PSMZ16/16S).
#[inline]
pub fn addr16(bp: u32, bw: u32, x: u32, y: u32) -> usize {
    let block = bp
        + ((y >> 1) & !31) * bw
        + ((x >> 1) & !31)
        + BLOCK16[((y >> 3) & 7) as usize][((x >> 4) & 3) as usize];
    let col = ((y & 7) >> 1) * 32 + COLUMN16[(y & 1) as usize][(x & 15) as usize];
    (((block % BLOCKS) << 7) + col) as usize
}

/// Endereço em bytes (PSMT8).
#[inline]
pub fn addr8(bp: u32, bw: u32, x: u32, y: u32) -> usize {
    let block = bp
        + ((y >> 1) & !31) * (bw >> 1).max(1)
        + ((x >> 2) & !31)
        + BLOCK32[((y >> 4) & 3) as usize][((x >> 4) & 7) as usize];
    let column = (y >> 2) & 3;
    let off = COLUMN8[(y & 3) as usize][(x & 15) as usize] ^ if column & 1 != 0 { 32 } else { 0 };
    (((block % BLOCKS) << 8) + column * 64 + off) as usize
}

/// Endereço em nibbles (PSMT4).
#[inline]
pub fn addr4(bp: u32, bw: u32, x: u32, y: u32) -> usize {
    let block = bp
        + ((y >> 2) & !31) * (bw >> 1).max(1)
        + ((x >> 2) & !31)
        + BLOCK16[((y >> 4) & 7) as usize][((x >> 5) & 3) as usize];
    let column = (y >> 2) & 3;
    let off = COLUMN4[(y & 3) as usize][(x & 31) as usize] ^ if column & 1 != 0 { 64 } else { 0 };
    (((block % BLOCKS) << 9) + column * 128 + off) as usize
}

/// Bits por pixel de um formato.
pub fn bpp(psm: u32) -> u32 {
    match psm {
        PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => 16,
        PSMT8 => 8,
        PSMT4 => 4,
        PSMCT24 | PSMZ24 => 24,
        _ => 32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_permutation(n: usize, f: impl Fn(u32, u32) -> usize, w: u32, h: u32) {
        let mut seen = vec![false; n];
        for y in 0..h {
            for x in 0..w {
                let a = f(x, y);
                assert!(a < n && !seen[a], "colisão em {x},{y} -> {a}");
                seen[a] = true;
            }
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn one_page_of_each_format_fills_8k_exactly() {
        is_permutation(2048, |x, y| addr32(0, 1, x, y), 64, 32);
        is_permutation(4096, |x, y| addr16(0, 1, x, y), 64, 64);
        is_permutation(8192, |x, y| addr8(0, 2, x, y), 128, 64);
        is_permutation(16384, |x, y| addr4(0, 2, x, y), 128, 128);
    }

    #[test]
    fn pages_tile_by_buffer_width() {
        // A página à direita da primeira começa 32 blocos depois.
        assert_eq!(addr32(0, 2, 64, 0), 32 * 64);
        assert_eq!(addr32(0, 2, 0, 32), 64 * 64);
        assert_eq!(addr32(32, 1, 0, 0), 32 * 64);
    }
}
