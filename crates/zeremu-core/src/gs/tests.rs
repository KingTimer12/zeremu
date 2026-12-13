use super::*;

/// FRAME_1 com fbp=0, fbw=1 (64 px), formato `psm`; SCISSOR cobrindo 64x64.
fn setup(psm: u32) -> Gs {
    let mut gs = Gs::default();
    gs.write_reg(FRAME_1, (1 << 16) | (u64::from(psm) << 24));
    gs.write_reg(SCISSOR_1, (63 << 16) | (63 << 48));
    gs.write_reg(PRMODECONT, 1);
    gs
}

fn xyz(x: u32, y: u32) -> u64 {
    u64::from(x * 16) | (u64::from(y * 16) << 16)
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> u64 {
    u64::from(u32::from_le_bytes([r, g, b, a])) | (u64::from(1.0f32.to_bits()) << 32)
}

#[test]
fn flat_sprite_fills_exactly_its_rectangle() {
    let mut gs = setup(PSMCT32);
    gs.write_reg(PRIM, 6);
    gs.write_reg(RGBAQ, rgba(10, 20, 30, 0x80));
    gs.write_reg(XYZ2, xyz(4, 4));
    gs.write_reg(XYZ2, xyz(8, 6));
    for y in 0..10 {
        for x in 0..10 {
            let inside = (4..8).contains(&x) && (4..6).contains(&y);
            let want = if inside { 0x801E_140A } else { 0 };
            assert_eq!(gs.read_pixel(PSMCT32, 0, 1, x, y), want, "{x},{y}");
        }
    }
    assert_eq!(gs.pixels, 8);
}

#[test]
fn triangle_covers_half_a_square() {
    let mut gs = setup(PSMCT32);
    gs.write_reg(PRIM, 3);
    gs.write_reg(RGBAQ, rgba(255, 0, 0, 0x80));
    gs.write_reg(XYZ2, xyz(0, 0));
    gs.write_reg(XYZ2, xyz(16, 0));
    gs.write_reg(XYZ2, xyz(0, 16));
    // 16*17/2 pixels com amostra no canto e bordas inclusivas.
    assert!((120..=153).contains(&gs.pixels), "{}", gs.pixels);
    assert_ne!(gs.read_pixel(PSMCT32, 0, 1, 1, 1), 0);
    assert_eq!(gs.read_pixel(PSMCT32, 0, 1, 15, 15), 0);
}

#[test]
fn host_to_local_transfer_lands_in_swizzled_memory() {
    let mut gs = Gs::default();
    // dbp=0x100, dbw=1, CT32; 2x2 em (3,5)
    gs.write_reg(BITBLTBUF, (0x100u64 << 32) | (1 << 48));
    gs.write_reg(TRXPOS, (3u64 << 32) | (5 << 48));
    gs.write_reg(TRXREG, 2 | (2 << 32));
    gs.write_reg(TRXDIR, 0);
    gs.write_reg(HWREG, 0x2222_2222_1111_1111);
    gs.write_reg(HWREG, 0x4444_4444_3333_3333);
    assert_eq!(gs.read_pixel(PSMCT32, 0x100, 1, 3, 5), 0x1111_1111);
    assert_eq!(gs.read_pixel(PSMCT32, 0x100, 1, 4, 5), 0x2222_2222);
    assert_eq!(gs.read_pixel(PSMCT32, 0x100, 1, 3, 6), 0x3333_3333);
    assert_eq!(gs.read_pixel(PSMCT32, 0x100, 1, 4, 6), 0x4444_4444);
}

#[test]
fn textured_sprite_with_8bit_clut() {
    let mut gs = setup(PSMCT32);
    // CLUT CT32 em bp 0x200: entrada 1 = verde.
    gs.write_pixel(PSMCT32, 0x200, 1, 1, 0, 0x8000_FF00, 0);
    // Textura T8 em bp 0x300, 16x16, toda com índice 1.
    for y in 0..16 {
        for x in 0..16 {
            gs.write_pixel(PSMT8, 0x300, 2, x, y, 1, 0);
        }
    }
    let tex0 = 0x300u64
        | (2 << 14)
        | (u64::from(PSMT8) << 20)
        | (4 << 26)
        | (4 << 30)
        | (1 << 34)
        | (1 << 35) // DECAL
        | (0x200 << 37)
        | (1 << 61);
    gs.write_reg(TEX0_1, tex0);
    gs.write_reg(PRIM, 6 | (1 << 4) | (1 << 8));
    gs.write_reg(RGBAQ, rgba(0x80, 0x80, 0x80, 0x80));
    gs.write_reg(UV, 0);
    gs.write_reg(XYZ2, xyz(0, 0));
    gs.write_reg(UV, (16 * 16) | ((16 * 16) << 16));
    gs.write_reg(XYZ2, xyz(16, 16));
    assert_eq!(gs.read_pixel(PSMCT32, 0, 1, 7, 9), 0x8000_FF00);
}

#[test]
fn gif_packed_packet_draws_and_finish_interrupts() {
    let mut gs = setup(PSMCT32);
    gs.imr = 0;
    // GIFtag: NLOOP=1, EOP, PRE com PRIM=sprite, PACKED, NREG=4: RGBAQ, XYZ2, XYZ2, A+D
    let tag = 1u128 | (1 << 15) | (1 << 46) | (6u128 << 47) | (4u128 << 60) | (0xE551u128 << 64);
    gs.gif_write(2, tag);
    gs.gif_write(2, 0xFF | (0x80u128 << 96));
    gs.gif_write(2, 16 | ((16u128) << 32));
    gs.gif_write(2, (32 * 16) | ((32u128 * 16) << 32));
    gs.gif_write(2, u128::from(FINISH as u64) << 64);
    assert!(gs.paths[2].idle());
    assert_eq!(gs.read_pixel(PSMCT32, 0, 1, 10, 10) & 0xFF_FFFF, 0xFF);
    assert!(gs.irq);
    assert_ne!(gs.csr & 2, 0);
}

#[test]
fn display_reads_the_framebuffer() {
    let mut gs = Gs::default();
    gs.write_pixel(PSMCT32, 0, 1, 2, 1, 0x0033_2211, 0);
    gs.pregs[0] = 1; // PMODE: circuito 1
    gs.pregs[7] = 1 << 9; // DISPFB1: fbw=1
    gs.pregs[8] = (63u64 << 32) | (31u64 << 44); // DISPLAY1: 64x32
    let f = gs.display_frame().expect("quadro");
    assert_eq!((f.width, f.height), (64, 32));
    let i = (64 + 2) * 4;
    assert_eq!(&f.rgba[i..i + 4], &[0x11, 0x22, 0x33, 0xFF]);
}

#[test]
fn alpha_blend_mixes_with_destination() {
    let mut gs = setup(PSMCT32);
    gs.write_pixel(PSMCT32, 0, 1, 0, 0, 0x0000_00C8, 0);
    // (Cs - Cd) * As + Cd
    gs.write_reg(ALPHA_1, (1 << 2) | (1 << 6));
    gs.write_reg(PRIM, 6 | (1 << 6));
    gs.write_reg(RGBAQ, rgba(0, 0, 0, 0x40));
    gs.write_reg(XYZ2, xyz(0, 0));
    gs.write_reg(XYZ2, xyz(1, 1));
    assert_eq!(gs.read_pixel(PSMCT32, 0, 1, 0, 0) & 0xFF, 100);
}

#[test]
fn bilinear_filter_blends_neighbour_texels() {
    let mut gs = setup(PSMCT32);
    // Textura CT32 2x2 em bp 0x300: coluna 0 preta, coluna 1 branca (alfa 0x80).
    for y in 0..2 {
        gs.write_pixel(PSMCT32, 0x300, 1, 0, y, 0x8000_0000, 0);
        gs.write_pixel(PSMCT32, 0x300, 1, 1, y, 0x80FF_FFFF, 0);
    }
    let tex0 = 0x300u64 | (1 << 14) | (1 << 26) | (1 << 30) | (1 << 34) | (1 << 35);
    gs.write_reg(TEX0_1, tex0);
    gs.write_reg(TEX1_1, 1 << 5);
    gs.write_reg(CLAMP_1, 1 | (1 << 2));
    gs.write_reg(PRIM, 6 | (1 << 4) | (1 << 8));
    gs.write_reg(RGBAQ, rgba(0x80, 0x80, 0x80, 0x80));
    // Um pixel amostrado no meio dos dois texels (u = 1.0).
    gs.write_reg(UV, 16 | (8 << 16));
    gs.write_reg(XYZ2, xyz(0, 0));
    gs.write_reg(UV, 16 | (8 << 16));
    gs.write_reg(XYZ2, xyz(1, 1));
    let r = gs.read_pixel(PSMCT32, 0, 1, 0, 0) & 0xFF;
    assert!((120..=135).contains(&r), "{r}");
}
