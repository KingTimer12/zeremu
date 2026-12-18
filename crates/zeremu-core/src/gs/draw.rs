//! Rasterizador em software: pontos, linhas, triângulos e sprites com textura (amostragem
//! mais próxima), névoa, teste de alfa, de profundidade e de alfa de destino, mistura e máscaras.

use super::swizzle::*;
use super::{
    ALPHA_1, CLAMP_1, COLCLAMP, FBA_1, FOGCOL, FRAME_1, Gs, PABE, SCISSOR_1, TEST_1, TEX0_1,
    TEX1_1, TEXA, Vertex, ZBUF_1, bits, expand16,
};

/// Estado do pipeline de pixels para uma primitiva.
pub(super) struct Ctx {
    pub(super) fbp: u32,
    pub(super) fbw: u32,
    pub(super) fpsm: u32,
    pub(super) fbmsk: u32,
    pub(super) zbp: u32,
    pub(super) zpsm: u32,
    pub(super) zmsk: bool,
    pub(super) sc: [i32; 4],
    pub(super) test: u64,
    pub(super) alpha: u64,
    pub(super) abe: bool,
    pub(super) pabe: bool,
    pub(super) colclamp: bool,
    pub(super) fba: bool,
    pub(super) iip: bool,
    pub(super) tme: bool,
    pub(super) fge: bool,
    pub(super) fst: bool,
    pub(super) tex0: u64,
    /// Filtro bilinear (TEX1.MMAG/MMIN lineares).
    pub(super) linear: bool,
    pub(super) clamp: u64,
    pub(super) texa: u64,
    pub(super) fogcol: u64,
    pub(super) clut16: bool,
}

/// Um fragmento: cor (0..255, alfa com 0x80 = 1.0), profundidade e névoa.
#[derive(Clone, Copy)]
pub(super) struct Frag {
    pub(super) rgba: [f32; 4],
    pub(super) z: f64,
    pub(super) s: f32,
    pub(super) t: f32,
    pub(super) q: f32,
    pub(super) fog: f32,
}

impl Frag {
    fn of(v: &Vertex, fst: bool) -> Self {
        let (s, t) = if fst {
            (v.u as f32 / 16.0, v.v as f32 / 16.0)
        } else {
            (v.s, v.t)
        };
        Self {
            rgba: v.rgba.map(f32::from),
            z: f64::from(v.z),
            s,
            t,
            q: if fst { 1.0 } else { v.q },
            fog: f32::from(v.fog),
        }
    }

    /// Interpola relativo ao vértice `a`: atributo igual nos três vértices sai exato (alfa 0x80
    /// continua 0x80), e a profundidade é `za` mais a parte inteira do deslocamento. A GPU
    /// (`gpu.wgsl`) usa a mesma fórmula.
    fn lerp3(a: &Self, b: &Self, c: &Self, w: [f32; 3]) -> Self {
        let m = |x: f32, y: f32, z: f32| x + w[1] * (y - x) + w[2] * (z - x);
        let dz = w[1] * (b.z as f32 - a.z as f32) + w[2] * (c.z as f32 - a.z as f32);
        Self {
            rgba: [0, 1, 2, 3].map(|i| m(a.rgba[i], b.rgba[i], c.rgba[i])),
            z: a.z + f64::from(dz.floor()),
            s: m(a.s, b.s, c.s),
            t: m(a.t, b.t, c.t),
            q: m(a.q, b.q, c.q),
            fog: m(a.fog, b.fog, c.fog),
        }
    }

    fn lerp(a: &Self, b: &Self, f: f32) -> Self {
        Self::lerp3(a, b, b, [1.0 - f, f, 0.0])
    }
}

impl Gs {
    fn ctx_state(&self) -> Ctx {
        let c = self.ctx();
        let at = self.attrs();
        let frame = self.regs[FRAME_1 + c];
        let zbuf = self.regs[ZBUF_1 + c];
        let sc = self.regs[SCISSOR_1 + c];
        Ctx {
            fbp: bits(frame, 0, 9) * 32,
            fbw: bits(frame, 16, 6).max(1),
            fpsm: bits(frame, 24, 6),
            fbmsk: (frame >> 32) as u32,
            zbp: bits(zbuf, 0, 9) * 32,
            zpsm: bits(zbuf, 24, 4) | 0x30,
            zmsk: zbuf >> 32 & 1 != 0,
            sc: [
                bits(sc, 0, 11) as i32,
                bits(sc, 16, 11) as i32,
                bits(sc, 32, 11) as i32,
                bits(sc, 48, 11) as i32,
            ],
            test: self.regs[TEST_1 + c],
            alpha: self.regs[ALPHA_1 + c],
            abe: at >> 6 & 1 != 0,
            pabe: self.regs[PABE] & 1 != 0,
            colclamp: self.regs[COLCLAMP] & 1 != 0,
            fba: self.regs[FBA_1 + c] & 1 != 0,
            iip: at >> 3 & 1 != 0,
            tme: at >> 4 & 1 != 0,
            fge: at >> 5 & 1 != 0,
            fst: at >> 8 & 1 != 0,
            tex0: self.regs[TEX0_1 + c],
            linear: {
                let t1 = self.regs[TEX1_1 + c];
                // MMAG (bit 5) ou MMIN (bits 6-8) linear, sem mipmap.
                t1 >> 5 & 1 != 0 || matches!(bits(t1, 6, 3), 1 | 3 | 5)
            },
            clamp: self.regs[CLAMP_1 + c],
            texa: self.regs[TEXA],
            fogcol: self.regs[FOGCOL],
            clut16: self.clut16,
        }
    }

    pub(crate) fn draw_point(&mut self, v: Vertex) {
        self.prims += 1;
        let c = self.ctx_state();
        let f = Frag::of(&v, c.fst);
        if let Some(g) = self.gpu.as_deref_mut() {
            g.point(&c, v.x >> 4, v.y >> 4, &f);
            return;
        }
        self.fragment(&c, v.x >> 4, v.y >> 4, f);
    }

    pub(crate) fn draw_line(&mut self, a: Vertex, b: Vertex) {
        self.prims += 1;
        let c = self.ctx_state();
        let (fa, fb) = (Frag::of(&a, c.fst), Frag::of(&b, c.fst));
        let (x0, y0, x1, y1) = (
            a.x as f32 / 16.0,
            a.y as f32 / 16.0,
            b.x as f32 / 16.0,
            b.y as f32 / 16.0,
        );
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as i32;
        for i in 0..steps {
            let t = i as f32 / steps as f32;
            let mut f = Frag::lerp(&fa, &fb, t);
            if !c.iip {
                f.rgba = fb.rgba;
            }
            let (x, y) = (x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
            let (x, y) = (x.floor() as i32, y.floor() as i32);
            match self.gpu.as_deref_mut() {
                Some(g) => g.point(&c, x, y, &f),
                None => self.fragment(&c, x, y, f),
            }
        }
    }

    pub(crate) fn draw_sprite(&mut self, a: Vertex, b: Vertex) {
        self.prims += 1;
        let c = self.ctx_state();
        let (fa, fb) = (Frag::of(&a, c.fst), Frag::of(&b, c.fst));
        let (ax, bx) = (a.x.min(b.x), a.x.max(b.x));
        let (ay, by) = (a.y.min(b.y), a.y.max(b.y));
        // Pixels cujo canto superior esquerdo fica dentro de [início, fim).
        let x0 = ((ax + 15) >> 4).max(c.sc[0]);
        let x1 = ((bx + 15) >> 4).min(c.sc[1] + 1);
        let y0 = ((ay + 15) >> 4).max(c.sc[2]);
        let y1 = ((by + 15) >> 4).min(c.sc[3] + 1);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if let Some(g) = self.gpu.as_deref_mut() {
            g.sprite(&c, [x0, y0, x1, y1], &a, &b, &fa, &fb);
            return;
        }
        let w = (b.x - a.x) as f32 / 16.0;
        let h = (b.y - a.y) as f32 / 16.0;
        for y in y0..y1 {
            let ty = if h == 0.0 {
                0.0
            } else {
                (y as f32 - a.y as f32 / 16.0) / h
            };
            for x in x0..x1 {
                let tx = if w == 0.0 {
                    0.0
                } else {
                    (x as f32 - a.x as f32 / 16.0) / w
                };
                let f = Frag {
                    rgba: fb.rgba,
                    z: fb.z,
                    s: fa.s + (fb.s - fa.s) * tx,
                    t: fa.t + (fb.t - fa.t) * ty,
                    q: fb.q,
                    fog: fb.fog,
                };
                self.fragment(&c, x, y, f);
            }
        }
    }

    pub(crate) fn draw_triangle(&mut self, a: Vertex, b: Vertex, v2: Vertex) {
        self.prims += 1;
        let c = self.ctx_state();
        let (fa, fb, fc) = (
            Frag::of(&a, c.fst),
            Frag::of(&b, c.fst),
            Frag::of(&v2, c.fst),
        );
        let flat = fc.rgba;
        let area = i64::from(b.x - a.x) * i64::from(v2.y - a.y)
            - i64::from(b.y - a.y) * i64::from(v2.x - a.x);
        if area == 0 {
            return;
        }
        let minx = (a.x.min(b.x).min(v2.x) >> 4).max(c.sc[0]);
        let maxx = ((a.x.max(b.x).max(v2.x) + 15) >> 4).min(c.sc[1] + 1);
        let miny = (a.y.min(b.y).min(v2.y) >> 4).max(c.sc[2]);
        let maxy = ((a.y.max(b.y).max(v2.y) + 15) >> 4).min(c.sc[3] + 1);
        if minx >= maxx || miny >= maxy {
            return;
        }
        if let Some(g) = self.gpu.as_deref_mut() {
            g.triangle(
                &c,
                [minx, miny, maxx, maxy],
                [&a, &b, &v2],
                [&fa, &fb, &fc],
                area,
            );
            return;
        }
        let edge = |p: &Vertex, q: &Vertex, x: i64, y: i64| {
            i64::from(q.x - p.x) * (y - i64::from(p.y))
                - i64::from(q.y - p.y) * (x - i64::from(p.x))
        };
        let inv = 1.0 / area as f64;
        for y in miny..maxy {
            let py = i64::from(y) * 16;
            for x in minx..maxx {
                let px = i64::from(x) * 16;
                let w0 = edge(&b, &v2, px, py);
                let w1 = edge(&v2, &a, px, py);
                let w2 = edge(&a, &b, px, py);
                let inside = if area > 0 {
                    w0 >= 0 && w1 >= 0 && w2 >= 0
                } else {
                    w0 <= 0 && w1 <= 0 && w2 <= 0
                };
                if !inside {
                    continue;
                }
                let w = [
                    (w0 as f64 * inv) as f32,
                    (w1 as f64 * inv) as f32,
                    (w2 as f64 * inv) as f32,
                ];
                let mut f = Frag::lerp3(&fa, &fb, &fc, w);
                if !c.iip {
                    f.rgba = flat;
                }
                self.fragment(&c, x, y, f);
            }
        }
    }

    /// Cor de um texel já convertida para RGBA8 (alfa 0x80 = 1.0).
    fn texel(&self, c: &Ctx, u: i32, v: i32) -> u32 {
        let tex = c.tex0;
        let tbp = bits(tex, 0, 14);
        let tbw = bits(tex, 14, 6).max(1);
        let psm = bits(tex, 20, 6);
        let tw = 1i32 << bits(tex, 26, 4).min(10);
        let th = 1i32 << bits(tex, 30, 4).min(10);
        let cl = c.clamp;
        let wrap = |x: i32, mode: u32, size: i32, min: i32, max: i32| -> u32 {
            (match mode {
                0 => x & (size - 1),
                1 => x.clamp(0, size - 1),
                2 => x.clamp(min, max),
                _ => (x & min) | max,
            }) as u32
        };
        let u = wrap(
            u,
            bits(cl, 0, 2),
            tw,
            bits(cl, 4, 10) as i32,
            bits(cl, 14, 10) as i32,
        );
        let v = wrap(
            v,
            bits(cl, 2, 2),
            th,
            bits(cl, 24, 10) as i32,
            bits(cl, 34, 10) as i32,
        );
        let raw = self.read_pixel(psm, tbp, tbw, u & 2047, v & 2047);
        let texa = c.texa;
        let ta0 = bits(texa, 0, 8);
        let ta1 = bits(texa, 32, 8);
        let aem = texa >> 15 & 1 != 0;
        let from16 = |v: u32| {
            let rgb = expand16(v) & 0xFF_FFFF;
            let a = if v & 0x8000 != 0 {
                ta1
            } else if aem && v & 0x7FFF == 0 {
                0
            } else {
                ta0
            };
            rgb | (a << 24)
        };
        match psm {
            PSMCT32 | PSMZ32 => raw,
            PSMCT24 | PSMZ24 => raw | (if aem && raw == 0 { 0 } else { ta0 } << 24),
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => from16(raw),
            _ => {
                let idx = match psm {
                    PSMT4 | PSMT4HL | PSMT4HH => (bits(tex, 56, 5) * 16 + raw) & 0xFF,
                    _ => raw & 0xFF,
                };
                let e = self.clut[idx as usize];
                if self.clut16 { from16(e & 0xFFFF) } else { e }
            }
        }
    }

    fn fragment(&mut self, c: &Ctx, x: i32, y: i32, f: Frag) {
        if x < c.sc[0] || x > c.sc[1] || y < c.sc[2] || y > c.sc[3] || x < 0 || y < 0 {
            return;
        }
        let (ux, uy) = (x as u32, y as u32);
        let mut col = f.rgba.map(|v| v.clamp(0.0, 255.0) as i32);
        if c.tme {
            let (tu, tv) = if c.fst {
                (f.s, f.t)
            } else {
                let tex = c.tex0;
                let tw = (1u32 << bits(tex, 26, 4).min(10)) as f32;
                let th = (1u32 << bits(tex, 30, 4).min(10)) as f32;
                let q = if f.q == 0.0 { 1.0 } else { f.q };
                (f.s / q * tw, f.t / q * th)
            };
            let t = if c.linear {
                let (fu, fv) = (tu - 0.5, tv - 0.5);
                let (u0, v0) = (fu.floor() as i32, fv.floor() as i32);
                let (au, av) = (fu - fu.floor(), fv - fv.floor());
                let px = [
                    self.texel(c, u0, v0),
                    self.texel(c, u0 + 1, v0),
                    self.texel(c, u0, v0 + 1),
                    self.texel(c, u0 + 1, v0 + 1),
                ];
                let w = [
                    (1.0 - au) * (1.0 - av),
                    au * (1.0 - av),
                    (1.0 - au) * av,
                    au * av,
                ];
                (0..4).fold(0u32, |acc, ch| {
                    let v: f32 = px
                        .iter()
                        .zip(w)
                        .map(|(p, w)| ((p >> (ch * 8)) & 0xFF) as f32 * w)
                        .sum();
                    acc | ((v.round() as u32).min(255) << (ch * 8))
                })
            } else {
                self.texel(c, tu.floor() as i32, tv.floor() as i32)
            };
            let tc = [t & 0xFF, (t >> 8) & 0xFF, (t >> 16) & 0xFF, t >> 24].map(|v| v as i32);
            let tcc = c.tex0 >> 34 & 1 != 0;
            let tfx = bits(c.tex0, 35, 2);
            let a = col[3];
            for i in 0..3 {
                col[i] = match tfx {
                    0 => (col[i] * tc[i]) >> 7,
                    1 => tc[i],
                    _ => ((col[i] * tc[i]) >> 7) + a,
                }
                .min(255);
            }
            col[3] = match (tfx, tcc) {
                (_, false) => a,
                (0, true) => ((a * tc[3]) >> 7).min(255),
                (2, true) => (a + tc[3]).min(255),
                _ => tc[3],
            };
        }
        if c.fge {
            let fog = f.fog.clamp(0.0, 255.0) as i32;
            let fc = [
                bits(c.fogcol, 0, 8),
                bits(c.fogcol, 8, 8),
                bits(c.fogcol, 16, 8),
            ];
            for i in 0..3 {
                col[i] = (fog * col[i] + (255 - fog) * fc[i] as i32) >> 8;
            }
        }

        // Teste de alfa
        let (mut fb_on, mut z_on, mut rgb_only) = (true, !c.zmsk, false);
        if c.test & 1 != 0 {
            let aref = bits(c.test, 4, 8) as i32;
            let pass = match bits(c.test, 1, 3) {
                0 => false,
                1 => true,
                2 => col[3] < aref,
                3 => col[3] <= aref,
                4 => col[3] == aref,
                5 => col[3] >= aref,
                6 => col[3] > aref,
                _ => col[3] != aref,
            };
            if !pass {
                match bits(c.test, 12, 2) {
                    0 => return,
                    1 => z_on = false,
                    2 => fb_on = false,
                    _ => {
                        z_on = false;
                        rgb_only = true;
                    }
                }
            }
        }

        let dst = self.read_pixel(c.fpsm, c.fbp, c.fbw, ux, uy);
        let dst = match c.fpsm {
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => expand16(dst),
            PSMCT24 | PSMZ24 => dst | 0x8000_0000,
            _ => dst,
        };

        // Teste de alfa de destino
        if c.test >> 14 & 1 != 0 {
            let bit = match c.fpsm {
                PSMCT16 | PSMCT16S => dst >> 31 & 1,
                _ => dst >> 31 & 1,
            };
            if bit != bits(c.test, 15, 1) {
                return;
            }
        }

        // Teste de profundidade
        let zmax = match c.zpsm {
            PSMZ32 => u32::MAX,
            PSMZ24 => 0xFF_FFFF,
            _ => 0xFFFF,
        };
        let z = f.z.clamp(0.0, f64::from(zmax)) as u32;
        if c.test >> 16 & 1 != 0 {
            let zt = bits(c.test, 17, 2);
            if zt != 1 {
                let old = self.read_pixel(c.zpsm, c.zbp, c.fbw, ux, uy);
                let pass = match zt {
                    0 => false,
                    2 => z >= old,
                    _ => z > old,
                };
                if !pass {
                    return;
                }
            }
        } else {
            z_on = false;
        }

        // Mistura
        if c.abe && (!c.pabe || col[3] & 0x80 != 0) {
            let d =
                [dst & 0xFF, (dst >> 8) & 0xFF, (dst >> 16) & 0xFF, dst >> 24].map(|v| v as i32);
            let al = c.alpha;
            let pick = |sel: u32, i: usize| match sel {
                0 => col[i],
                1 => d[i],
                _ => 0,
            };
            let cf = match bits(al, 4, 2) {
                0 => col[3],
                1 => d[3],
                _ => bits(al, 32, 8) as i32,
            };
            let (sa, sb, sd) = (bits(al, 0, 2), bits(al, 2, 2), bits(al, 6, 2));
            let blended =
                [0, 1, 2].map(|i| (((pick(sa, i) - pick(sb, i)) * cf) >> 7) + pick(sd, i));
            col[..3].copy_from_slice(&blended);
        }
        for v in &mut col[..3] {
            *v = if c.colclamp {
                (*v).clamp(0, 255)
            } else {
                *v & 0xFF
            };
        }
        if c.fba {
            col[3] |= 0x80;
        }

        self.pixels += 1;
        if fb_on {
            let mut mask = c.fbmsk;
            if rgb_only {
                mask |= 0xFF00_0000;
            }
            let (r, g, b, a) = (
                col[0] as u32,
                col[1] as u32,
                col[2] as u32,
                col[3] as u32 & 0xFF,
            );
            match c.fpsm {
                PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => {
                    let v = (r >> 3) | ((g >> 3) << 5) | ((b >> 3) << 10) | ((a >> 7) << 15);
                    let m = ((mask >> 3) & 0x1F)
                        | (((mask >> 11) & 0x1F) << 5)
                        | (((mask >> 19) & 0x1F) << 10)
                        | ((mask >> 31) << 15);
                    let m = if rgb_only { m | 0x8000 } else { m };
                    self.write_pixel(c.fpsm, c.fbp, c.fbw, ux, uy, v, m | 0xFFFF_0000);
                }
                _ => self.write_pixel(
                    c.fpsm,
                    c.fbp,
                    c.fbw,
                    ux,
                    uy,
                    r | (g << 8) | (b << 16) | (a << 24),
                    mask,
                ),
            }
        }
        if z_on {
            self.write_pixel(c.zpsm, c.zbp, c.fbw, ux, uy, z, 0);
        }
    }
}
