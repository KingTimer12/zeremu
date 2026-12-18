// Graphics Synthesizer em compute shaders.
//
// A memória local (4 MiB) fica inteira num storage buffer, no layout swizzled do hardware,
// exatamente como no renderizador em software (`draw.rs` / `swizzle.rs`). Cada comando vira um
// dispatch; no desenho, cada thread é dona de um pixel da tela e aplica as primitivas da sua tile
// na ordem em que chegaram, então não há corrida entre primitivas sobrepostas.
//
// Escritas que não ocupam a palavra inteira (16, 8 e 4 bits) usam atomicAnd/atomicOr: threads
// vizinhas podem dividir uma palavra, mas cada uma só mexe nos próprios bits.

struct Params {
    p0: vec4<u32>,
    p1: vec4<u32>,
    p2: vec4<u32>,
    p3: vec4<u32>,
}

@group(0) @binding(0) var<storage, read_write> vram: array<atomic<u32>>;
@group(0) @binding(1) var<storage, read_write> clut: array<u32, 256>;
@group(0) @binding(2) var<storage, read> prims: array<u32>;
@group(0) @binding(3) var<storage, read> ctxs: array<u32>;
@group(0) @binding(4) var<storage, read> aux: array<u32>;
@group(0) @binding(5) var<uniform> P: Params;
@group(0) @binding(6) var<storage, read_write> frame: array<u32>;

const PSMCT32: u32 = 0x00u;
const PSMCT24: u32 = 0x01u;
const PSMCT16: u32 = 0x02u;
const PSMCT16S: u32 = 0x0Au;
const PSMT8: u32 = 0x13u;
const PSMT4: u32 = 0x14u;
const PSMT8H: u32 = 0x1Bu;
const PSMT4HL: u32 = 0x24u;
const PSMT4HH: u32 = 0x2Cu;
const PSMZ32: u32 = 0x30u;
const PSMZ24: u32 = 0x31u;
const PSMZ16: u32 = 0x32u;
const PSMZ16S: u32 = 0x3Au;

const WORDS: u32 = 1048576u; // 4 MiB / 4

// Tamanhos fixos dos registros empacotados pela CPU (ver gpu.rs).
const CTX_WORDS: u32 = 24u;
const PRIM_WORDS: u32 = 50u;

fn bit(v: u32, i: u32) -> u32 {
    return (v >> i) & 1u;
}

fn field(v: u32, lo: u32, len: u32) -> u32 {
    return (v >> lo) & ((1u << len) - 1u);
}

// ---------- swizzle (as tabelas de swizzle.rs escritas como entrelaçamento de bits) ----------

fn block32(x: u32, y: u32) -> u32 {
    return bit(x, 0u) | (bit(y, 0u) << 1u) | (bit(x, 1u) << 2u) | (bit(y, 1u) << 3u) | (bit(x, 2u) << 4u);
}

fn block16(x: u32, y: u32) -> u32 {
    return bit(y, 0u) | (bit(x, 0u) << 1u) | (bit(y, 1u) << 2u) | (bit(x, 1u) << 3u) | (bit(y, 2u) << 4u);
}

fn addr32(bp: u32, bw: u32, x: u32, y: u32) -> u32 {
    let block = bp + (y & ~31u) * bw + ((x >> 1u) & ~31u) + block32((x >> 3u) & 7u, (y >> 3u) & 3u);
    let col = ((y & 7u) >> 1u) * 16u + (bit(x, 0u) | (bit(y, 0u) << 1u) | (((x & 7u) >> 1u) << 2u));
    return (((block % 16384u) << 6u) + col);
}

fn addr16(bp: u32, bw: u32, x: u32, y: u32) -> u32 {
    let block = bp + ((y >> 1u) & ~31u) * bw + ((x >> 1u) & ~31u) + block16((x >> 4u) & 3u, (y >> 3u) & 7u);
    let c = bit(x, 3u) | (bit(x, 0u) << 1u) | (bit(y, 0u) << 2u) | (bit(x, 1u) << 3u) | (bit(x, 2u) << 4u);
    let col = ((y & 7u) >> 1u) * 32u + c;
    return (((block % 16384u) << 7u) + col);
}

fn addr8(bp: u32, bw: u32, x: u32, y: u32) -> u32 {
    let block = bp + ((y >> 1u) & ~31u) * max(bw >> 1u, 1u) + ((x >> 2u) & ~31u) + block32((x >> 4u) & 7u, (y >> 4u) & 3u);
    let column = (y >> 2u) & 3u;
    let y1 = bit(y, 1u);
    var off = y1 | (bit(x, 3u) << 1u) | (bit(x, 0u) << 2u) | (bit(y, 0u) << 3u) | (bit(x, 1u) << 4u) | ((bit(x, 2u) ^ y1) << 5u);
    if (column & 1u) != 0u {
        off = off ^ 32u;
    }
    return (((block % 16384u) << 8u) + column * 64u + off);
}

fn addr4(bp: u32, bw: u32, x: u32, y: u32) -> u32 {
    let block = bp + ((y >> 2u) & ~31u) * max(bw >> 1u, 1u) + ((x >> 2u) & ~31u) + block16((x >> 5u) & 3u, (y >> 4u) & 7u);
    let column = (y >> 2u) & 3u;
    let y1 = bit(y, 1u);
    var off = y1 | (bit(x, 3u) << 1u) | (bit(x, 4u) << 2u) | (bit(x, 0u) << 3u) | (bit(y, 0u) << 4u) | (bit(x, 1u) << 5u) | ((bit(x, 2u) ^ y1) << 6u);
    if (column & 1u) != 0u {
        off = off ^ 64u;
    }
    return (((block % 16384u) << 9u) + column * 128u + off);
}

// ---------- acesso à memória ----------

fn rd32(w: u32) -> u32 {
    return atomicLoad(&vram[w & (WORDS - 1u)]);
}

// Troca os bits de `keep == 0` pelos de `v`.
fn put(w: u32, v: u32, keep: u32) {
    let i = w & (WORDS - 1u);
    atomicAnd(&vram[i], keep);
    atomicOr(&vram[i], v & ~keep);
}

fn read_pixel(psm: u32, bp: u32, bw: u32, x: u32, y: u32) -> u32 {
    switch psm {
        case 0x00u, 0x30u: {
            return rd32(addr32(bp, bw, x, y));
        }
        case 0x01u, 0x31u: {
            return rd32(addr32(bp, bw, x, y)) & 0xFFFFFFu;
        }
        case 0x02u, 0x0Au, 0x32u, 0x3Au: {
            let h = addr16(bp, bw, x, y);
            return (rd32(h >> 1u) >> ((h & 1u) * 16u)) & 0xFFFFu;
        }
        case 0x13u: {
            let b = addr8(bp, bw, x, y);
            return (rd32(b >> 2u) >> ((b & 3u) * 8u)) & 0xFFu;
        }
        case 0x14u: {
            let n = addr4(bp, bw, x, y);
            return (rd32(n >> 3u) >> ((n & 7u) * 4u)) & 0xFu;
        }
        case 0x1Bu: {
            return rd32(addr32(bp, bw, x, y)) >> 24u;
        }
        case 0x24u: {
            return (rd32(addr32(bp, bw, x, y)) >> 24u) & 0xFu;
        }
        case 0x2Cu: {
            return rd32(addr32(bp, bw, x, y)) >> 28u;
        }
        default: {
            return rd32(addr32(bp, bw, x, y));
        }
    }
}

// `mask` tem 1 nos bits que não mudam (como Gs::write_pixel).
fn write_pixel(psm: u32, bp: u32, bw: u32, x: u32, y: u32, v: u32, mask: u32) {
    switch psm {
        case 0x00u, 0x30u: {
            put(addr32(bp, bw, x, y), v, mask);
        }
        case 0x01u, 0x31u: {
            put(addr32(bp, bw, x, y), v, mask | 0xFF000000u);
        }
        case 0x02u, 0x0Au, 0x32u, 0x3Au: {
            let h = addr16(bp, bw, x, y);
            let sh = (h & 1u) * 16u;
            put(h >> 1u, (v & 0xFFFFu) << sh, ~(0xFFFFu << sh) | ((mask & 0xFFFFu) << sh));
        }
        case 0x13u: {
            let b = addr8(bp, bw, x, y);
            let sh = (b & 3u) * 8u;
            put(b >> 2u, (v & 0xFFu) << sh, ~(0xFFu << sh));
        }
        case 0x14u: {
            let n = addr4(bp, bw, x, y);
            let sh = (n & 7u) * 4u;
            put(n >> 3u, (v & 0xFu) << sh, ~(0xFu << sh));
        }
        case 0x1Bu: {
            put(addr32(bp, bw, x, y), v << 24u, 0x00FFFFFFu);
        }
        case 0x24u: {
            put(addr32(bp, bw, x, y), (v & 0xFu) << 24u, ~0x0F000000u);
        }
        case 0x2Cu: {
            put(addr32(bp, bw, x, y), (v & 0xFu) << 28u, ~0xF0000000u);
        }
        default: {}
    }
}

fn expand16(v: u32) -> u32 {
    let r = (v & 0x1Fu) << 3u;
    let g = ((v >> 5u) & 0x1Fu) << 3u;
    let b = ((v >> 10u) & 0x1Fu) << 3u;
    var a = 0u;
    if (v & 0x8000u) != 0u {
        a = 0x80u;
    }
    return r | (g << 8u) | (b << 16u) | (a << 24u);
}

fn is16(psm: u32) -> bool {
    return psm == PSMCT16 || psm == PSMCT16S || psm == PSMZ16 || psm == PSMZ16S;
}

// ---------- transferência host -> memória local ----------
// aux[data + 2i] = x | y << 16, aux[data + 2i + 1] = valor.

@compute @workgroup_size(256)
fn cs_write(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= P.p1.x {
        return;
    }
    let xy = aux[P.p0.w + 2u * i];
    let v = aux[P.p0.w + 2u * i + 1u];
    write_pixel(P.p0.x, P.p0.y, P.p0.z, xy & 0xFFFFu, xy >> 16u, v, 0u);
}

// ---------- cópia dentro da memória local ----------

@compute @workgroup_size(16, 16)
fn cs_copy(@builtin(global_invocation_id) id: vec3<u32>) {
    let w = P.p2.z;
    let h = P.p2.w;
    if id.x >= w || id.y >= h {
        return;
    }
    let v = read_pixel(P.p0.x, P.p0.y, P.p0.z, (P.p1.z + id.x) & 2047u, (P.p1.w + id.y) & 2047u);
    write_pixel(P.p0.w, P.p1.x, P.p1.y, (P.p2.x + id.x) & 2047u, (P.p2.y + id.y) & 2047u, v, 0u);
}

// ---------- saída de vídeo ----------
// p0 = (fbp, fbw, psm, dbx), p1 = (dby, largura, altura). Uma palavra RGBA (A = 255) por pixel.

@compute @workgroup_size(16, 16)
fn cs_display(@builtin(global_invocation_id) id: vec3<u32>) {
    let w = P.p1.y;
    if id.x >= w || id.y >= P.p1.z {
        return;
    }
    let psm = P.p0.z;
    let x = (P.p0.w + id.x) & 2047u;
    let y = (P.p1.x + id.y) & 2047u;
    var c: u32;
    if psm == PSMCT16 || psm == PSMCT16S {
        c = expand16(read_pixel(psm, P.p0.x, P.p0.y, x, y));
    } else {
        c = read_pixel(PSMCT32, P.p0.x, P.p0.y, x, y);
    }
    frame[id.y * w + id.x] = c | 0xFF000000u;
}

// ---------- carga da CLUT ----------

@compute @workgroup_size(256)
fn cs_clut(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if i >= P.p1.z {
        return;
    }
    let cbp = P.p0.x;
    let fmt = P.p0.y;
    let csm = P.p0.z;
    let texclut = P.p0.w;
    let eight = P.p1.x != 0u;
    let base = P.p1.y;
    var x: u32;
    var y: u32;
    if csm == 1u {
        x = field(texclut, 6u, 6u) * 16u + i;
        y = field(texclut, 12u, 10u);
    } else if eight {
        let j = (i & 0xE7u) | ((i & 8u) << 1u) | ((i & 0x10u) >> 1u);
        x = j % 16u;
        y = j / 16u;
    } else {
        x = i % 8u;
        y = i / 8u;
    }
    var bw = 1u;
    if csm == 1u {
        bw = field(texclut, 0u, 6u);
    }
    clut[(base + i) & 0xFFu] = read_pixel(fmt, cbp, max(bw, 1u), x, y);
}

// ---------- desenho ----------

struct Frag {
    rgba: vec4<f32>,
    zi: u32,
    s: f32,
    t: f32,
    q: f32,
    fog: f32,
}

fn pu(p: u32, i: u32) -> u32 {
    return prims[p * PRIM_WORDS + i];
}

fn pi(p: u32, i: u32) -> i32 {
    return bitcast<i32>(prims[p * PRIM_WORDS + i]);
}

fn pf(p: u32, i: u32) -> f32 {
    return bitcast<f32>(prims[p * PRIM_WORDS + i]);
}

fn cu(c: u32, i: u32) -> u32 {
    return ctxs[c * CTX_WORDS + i];
}

// Atributos do vértice `v` (0..2): r g b a z s t q fog a partir da palavra 23.
fn vattr(p: u32, v: u32, i: u32) -> f32 {
    return pf(p, 23u + v * 9u + i);
}

fn vfrag(p: u32, v: u32) -> Frag {
    var f: Frag;
    f.rgba = vec4<f32>(vattr(p, v, 0u), vattr(p, v, 1u), vattr(p, v, 2u), vattr(p, v, 3u));
    f.zi = pu(p, 23u + v * 9u + 4u);
    f.s = vattr(p, v, 5u);
    f.t = vattr(p, v, 6u);
    f.q = vattr(p, v, 7u);
    f.fog = vattr(p, v, 8u);
    return f;
}

fn wrap(x: i32, mode: u32, size: i32, mn: i32, mx: i32) -> u32 {
    switch mode {
        case 0u: {
            return u32(x & (size - 1));
        }
        case 1u: {
            return u32(clamp(x, 0, size - 1));
        }
        case 2u: {
            return u32(clamp(x, mn, mx));
        }
        default: {
            return u32((x & mn) | mx);
        }
    }
}

fn from16(v: u32, ta0: u32, ta1: u32, aem: bool) -> u32 {
    let rgb = expand16(v) & 0xFFFFFFu;
    var a = ta0;
    if (v & 0x8000u) != 0u {
        a = ta1;
    } else if aem && (v & 0x7FFFu) == 0u {
        a = 0u;
    }
    return rgb | (a << 24u);
}

fn texel(c: u32, u: i32, v: i32) -> u32 {
    let tex_lo = cu(c, 10u);
    let tex_hi = cu(c, 11u);
    let tbp = field(tex_lo, 0u, 14u);
    let tbw = max(field(tex_lo, 14u, 6u), 1u);
    let psm = field(tex_lo, 20u, 6u);
    let tw = i32(cu(c, 21u));
    let th = i32(cu(c, 22u));
    let cl_lo = cu(c, 12u);
    let cl_hi = cu(c, 13u);
    // CLAMP: WMS 0-1, WMT 2-3, MINU 4-13, MAXU 14-23, MINV 24-33, MAXV 34-43.
    let minv = (cl_lo >> 24u) | ((cl_hi & 3u) << 8u);
    let maxv = field(cl_hi, 2u, 10u);
    let uu = wrap(u, field(cl_lo, 0u, 2u), tw, i32(field(cl_lo, 4u, 10u)), i32(field(cl_lo, 14u, 10u)));
    let vv = wrap(v, field(cl_lo, 2u, 2u), th, i32(minv), i32(maxv));
    let raw = read_pixel(psm, tbp, tbw, uu & 2047u, vv & 2047u);
    let texa_lo = cu(c, 14u);
    let texa_hi = cu(c, 15u);
    let ta0 = field(texa_lo, 0u, 8u);
    let ta1 = field(texa_hi, 0u, 8u);
    let aem = bit(texa_lo, 15u) != 0u;
    switch psm {
        case 0x00u, 0x30u: {
            return raw;
        }
        case 0x01u, 0x31u: {
            var a = ta0;
            if aem && raw == 0u {
                a = 0u;
            }
            return raw | (a << 24u);
        }
        case 0x02u, 0x0Au, 0x32u, 0x3Au: {
            return from16(raw, ta0, ta1, aem);
        }
        default: {
            var idx = raw & 0xFFu;
            if psm == PSMT4 || psm == PSMT4HL || psm == PSMT4HH {
                // CSA: bits 56-60 de TEX0.
                idx = (field(tex_hi, 24u, 5u) * 16u + raw) & 0xFFu;
            }
            let e = clut[idx];
            if bit(cu(c, 6u), 10u) != 0u {
                return from16(e & 0xFFFFu, ta0, ta1, aem);
            }
            return e;
        }
    }
}

fn fragment(c: u32, x: i32, y: i32, f: Frag) {
    let sc0 = bitcast<i32>(cu(c, 17u));
    let sc1 = bitcast<i32>(cu(c, 18u));
    let sc2 = bitcast<i32>(cu(c, 19u));
    let sc3 = bitcast<i32>(cu(c, 20u));
    if x < sc0 || x > sc1 || y < sc2 || y > sc3 || x < 0 || y < 0 {
        return;
    }
    let ux = u32(x);
    let uy = u32(y);
    let flags = cu(c, 6u);
    let fbp = cu(c, 0u);
    let fbw = cu(c, 1u);
    let fpsm = cu(c, 2u);
    let test = cu(c, 7u);
    let tex_hi = cu(c, 11u);
    var col = vec4<i32>(clamp(f.rgba, vec4<f32>(0.0), vec4<f32>(255.0)));

    if bit(flags, 6u) != 0u {
        var tu: f32;
        var tv: f32;
        if bit(flags, 8u) != 0u {
            tu = f.s;
            tv = f.t;
        } else {
            var q = f.q;
            if q == 0.0 {
                q = 1.0;
            }
            tu = f.s / q * f32(cu(c, 21u));
            tv = f.t / q * f32(cu(c, 22u));
        }
        var t: u32;
        if bit(flags, 9u) != 0u {
            let fu = tu - 0.5;
            let fv = tv - 0.5;
            let u0 = i32(floor(fu));
            let v0 = i32(floor(fv));
            let au = fu - floor(fu);
            let av = fv - floor(fv);
            let p0 = texel(c, u0, v0);
            let p1 = texel(c, u0 + 1, v0);
            let p2 = texel(c, u0, v0 + 1);
            let p3 = texel(c, u0 + 1, v0 + 1);
            let w0 = (1.0 - au) * (1.0 - av);
            let w1 = au * (1.0 - av);
            let w2 = (1.0 - au) * av;
            let w3 = au * av;
            t = 0u;
            for (var ch = 0u; ch < 4u; ch++) {
                let sh = ch * 8u;
                let v = f32((p0 >> sh) & 0xFFu) * w0 + f32((p1 >> sh) & 0xFFu) * w1
                    + f32((p2 >> sh) & 0xFFu) * w2 + f32((p3 >> sh) & 0xFFu) * w3;
                t = t | (min(u32(round(v)), 255u) << sh);
            }
        } else {
            t = texel(c, i32(floor(tu)), i32(floor(tv)));
        }
        let tc = vec4<i32>(i32(t & 0xFFu), i32((t >> 8u) & 0xFFu), i32((t >> 16u) & 0xFFu), i32(t >> 24u));
        // TEX0: TCC bit 34, TFX bits 35-36.
        let tcc = bit(tex_hi, 2u) != 0u;
        let tfx = field(tex_hi, 3u, 2u);
        let a = col.w;
        for (var i = 0; i < 3; i++) {
            var v: i32;
            if tfx == 0u {
                v = (col[i] * tc[i]) >> 7u;
            } else if tfx == 1u {
                v = tc[i];
            } else {
                v = ((col[i] * tc[i]) >> 7u) + a;
            }
            col[i] = min(v, 255);
        }
        if !tcc {
            col.w = a;
        } else if tfx == 0u {
            col.w = min((a * tc.w) >> 7u, 255);
        } else if tfx == 2u {
            col.w = min(a + tc.w, 255);
        } else {
            col.w = tc.w;
        }
    }
    if bit(flags, 7u) != 0u {
        let fog = i32(clamp(f.fog, 0.0, 255.0));
        let fc = cu(c, 16u);
        for (var i = 0; i < 3; i++) {
            let k = i32((fc >> (u32(i) * 8u)) & 0xFFu);
            col[i] = (fog * col[i] + (255 - fog) * k) >> 8u;
        }
    }

    // Teste de alfa
    var fb_on = true;
    var z_on = bit(flags, 0u) == 0u;
    var rgb_only = false;
    if (test & 1u) != 0u {
        let aref = i32(field(test, 4u, 8u));
        var ok: bool;
        switch field(test, 1u, 3u) {
            case 0u: { ok = false; }
            case 1u: { ok = true; }
            case 2u: { ok = col.w < aref; }
            case 3u: { ok = col.w <= aref; }
            case 4u: { ok = col.w == aref; }
            case 5u: { ok = col.w >= aref; }
            case 6u: { ok = col.w > aref; }
            default: { ok = col.w != aref; }
        }
        if !ok {
            switch field(test, 12u, 2u) {
                case 0u: { return; }
                case 1u: { z_on = false; }
                case 2u: { fb_on = false; }
                default: {
                    z_on = false;
                    rgb_only = true;
                }
            }
        }
    }

    var dst = read_pixel(fpsm, fbp, fbw, ux, uy);
    if is16(fpsm) {
        dst = expand16(dst);
    } else if fpsm == PSMCT24 || fpsm == PSMZ24 {
        dst = dst | 0x80000000u;
    }

    // Teste de alfa de destino
    if bit(test, 14u) != 0u {
        if (dst >> 31u) != bit(test, 15u) {
            return;
        }
    }

    // Teste de profundidade
    let zbp = cu(c, 4u);
    let zpsm = cu(c, 5u);
    var zmax = 0xFFFFu;
    if zpsm == PSMZ32 {
        zmax = 0xFFFFFFFFu;
    } else if zpsm == PSMZ24 {
        zmax = 0xFFFFFFu;
    }
    let z = min(f.zi, zmax);
    if bit(test, 16u) != 0u {
        let zt = field(test, 17u, 2u);
        if zt != 1u {
            let old = read_pixel(zpsm, zbp, fbw, ux, uy);
            var ok = false;
            if zt == 2u {
                ok = z >= old;
            } else if zt == 3u {
                ok = z > old;
            }
            if !ok {
                return;
            }
        }
    } else {
        z_on = false;
    }

    // Mistura
    if bit(flags, 1u) != 0u && (bit(flags, 2u) == 0u || (col.w & 0x80) != 0) {
        let d = vec4<i32>(i32(dst & 0xFFu), i32((dst >> 8u) & 0xFFu), i32((dst >> 16u) & 0xFFu), i32(dst >> 24u));
        let al = cu(c, 8u);
        let fix = i32(field(cu(c, 9u), 0u, 8u));
        var cf: i32;
        switch field(al, 4u, 2u) {
            case 0u: { cf = col.w; }
            case 1u: { cf = d.w; }
            default: { cf = fix; }
        }
        let sa = field(al, 0u, 2u);
        let sb = field(al, 2u, 2u);
        let sd = field(al, 6u, 2u);
        var res = col;
        for (var i = 0; i < 3; i++) {
            var va = 0;
            if sa == 0u { va = col[i]; } else if sa == 1u { va = d[i]; }
            var vb = 0;
            if sb == 0u { vb = col[i]; } else if sb == 1u { vb = d[i]; }
            var vd = 0;
            if sd == 0u { vd = col[i]; } else if sd == 1u { vd = d[i]; }
            res[i] = (((va - vb) * cf) >> 7u) + vd;
        }
        col = res;
    }
    for (var i = 0; i < 3; i++) {
        if bit(flags, 3u) != 0u {
            col[i] = clamp(col[i], 0, 255);
        } else {
            col[i] = col[i] & 0xFF;
        }
    }
    if bit(flags, 4u) != 0u {
        col.w = col.w | 0x80;
    }

    if fb_on {
        var mask = cu(c, 3u);
        if rgb_only {
            mask = mask | 0xFF000000u;
        }
        let r = u32(col.x);
        let g = u32(col.y);
        let b = u32(col.z);
        let a = u32(col.w) & 0xFFu;
        if is16(fpsm) {
            let v = (r >> 3u) | ((g >> 3u) << 5u) | ((b >> 3u) << 10u) | ((a >> 7u) << 15u);
            var m = ((mask >> 3u) & 0x1Fu) | (((mask >> 11u) & 0x1Fu) << 5u)
                | (((mask >> 19u) & 0x1Fu) << 10u) | ((mask >> 31u) << 15u);
            if rgb_only {
                m = m | 0x8000u;
            }
            write_pixel(fpsm, fbp, fbw, ux, uy, v, m | 0xFFFF0000u);
        } else {
            write_pixel(fpsm, fbp, fbw, ux, uy, r | (g << 8u) | (b << 16u) | (a << 24u), mask);
        }
    }
    if z_on {
        write_pixel(zpsm, zbp, fbw, ux, uy, z, 0u);
    }
}

// Prim: 0 tipo (0 triângulo, 1 sprite, 2 ponto), 1 contexto, 2-5 x0 y0 x1 y1 (pixels, fim
// exclusivo), 6-8 A, 9-11 B, 12-14 C das arestas (inteiras, C em x0,y0), 15 área (f32),
// 16 flags (bit 0 arestas inteiras exatas, bit 1 área positiva), 17-22 posições dos vértices
// (1/16 pixel), 23.. atributos de 3 vértices (r g b a z s t q fog).

fn edge_f(p: u32, i: u32, j: u32, px: f32, py: f32) -> f32 {
    let ax = f32(pi(p, 17u + i * 2u));
    let ay = f32(pi(p, 18u + i * 2u));
    let bx = f32(pi(p, 17u + j * 2u));
    let by = f32(pi(p, 18u + j * 2u));
    return (bx - ax) * (py - ay) - (by - ay) * (px - ax);
}

fn draw_prim(p: u32, x: i32, y: i32) {
    let x0 = pi(p, 2u);
    let y0 = pi(p, 3u);
    if x < x0 || y < y0 || x >= pi(p, 4u) || y >= pi(p, 5u) {
        return;
    }
    let kind = pu(p, 0u);
    let c = pu(p, 1u);
    if kind == 2u {
        fragment(c, x, y, vfrag(p, 0u));
        return;
    }
    if kind == 1u {
        let fa = vfrag(p, 0u);
        var f = vfrag(p, 1u);
        let ax = f32(pi(p, 17u)) / 16.0;
        let ay = f32(pi(p, 18u)) / 16.0;
        let w = (f32(pi(p, 19u)) - f32(pi(p, 17u))) / 16.0;
        let h = (f32(pi(p, 20u)) - f32(pi(p, 18u))) / 16.0;
        var tx = 0.0;
        if w != 0.0 {
            tx = (f32(x) - ax) / w;
        }
        var ty = 0.0;
        if h != 0.0 {
            ty = (f32(y) - ay) / h;
        }
        f.s = fa.s + (f.s - fa.s) * tx;
        f.t = fa.t + (f.t - fa.t) * ty;
        fragment(c, x, y, f);
        return;
    }
    let fl = pu(p, 16u);
    var e0: f32;
    var e1: f32;
    var e2: f32;
    var inside: bool;
    if (fl & 1u) != 0u {
        let dx = x - x0;
        let dy = y - y0;
        let i0 = pi(p, 12u) + pi(p, 6u) * dx + pi(p, 9u) * dy;
        let i1 = pi(p, 13u) + pi(p, 7u) * dx + pi(p, 10u) * dy;
        let i2 = pi(p, 14u) + pi(p, 8u) * dx + pi(p, 11u) * dy;
        if (fl & 2u) != 0u {
            inside = i0 >= 0 && i1 >= 0 && i2 >= 0;
        } else {
            inside = i0 <= 0 && i1 <= 0 && i2 <= 0;
        }
        e0 = f32(i0);
        e1 = f32(i1);
        e2 = f32(i2);
    } else {
        let px = f32(x) * 16.0;
        let py = f32(y) * 16.0;
        e0 = edge_f(p, 1u, 2u, px, py);
        e1 = edge_f(p, 2u, 0u, px, py);
        e2 = edge_f(p, 0u, 1u, px, py);
        if (fl & 2u) != 0u {
            inside = e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0;
        } else {
            inside = e0 <= 0.0 && e1 <= 0.0 && e2 <= 0.0;
        }
    }
    if !inside {
        return;
    }
    // Divisão (não multiplicação pelo inverso): com E e área exatos em f32 dá o mesmo
    // arredondamento que o software, que calcula em f64.
    let area = pf(p, 15u);
    let w0 = e0 / area;
    let w1 = e1 / area;
    let w2 = e2 / area;
    let a = vfrag(p, 0u);
    let b = vfrag(p, 1u);
    let cc = vfrag(p, 2u);
    // Relativo ao vértice a, como Frag::lerp3 no software.
    var f: Frag;
    f.rgba = a.rgba + w1 * (b.rgba - a.rgba) + w2 * (cc.rgba - a.rgba);
    let za = f32(a.zi);
    let dz = floor(w1 * (f32(b.zi) - za) + w2 * (f32(cc.zi) - za));
    if dz < 0.0 {
        let d = u32(min(-dz, 4294967040.0));
        f.zi = select(a.zi - d, 0u, d > a.zi);
    } else {
        let d = u32(min(dz, 4294967040.0));
        f.zi = select(a.zi + d, 0xFFFFFFFFu, d > 0xFFFFFFFFu - a.zi);
    }
    f.s = a.s + w1 * (b.s - a.s) + w2 * (cc.s - a.s);
    f.t = a.t + w1 * (b.t - a.t) + w2 * (cc.t - a.t);
    f.q = a.q + w1 * (b.q - a.q) + w2 * (cc.q - a.q);
    f.fog = a.fog + w1 * (b.fog - a.fog) + w2 * (cc.fog - a.fog);
    if bit(cu(c, 6u), 5u) == 0u {
        f.rgba = cc.rgba;
    }
    fragment(c, x, y, f);
}

// p0 = (tile x0, tile y0, tiles por linha, início das faixas em aux).
// aux[faixas + 2 * tile] = (início, quantidade) na lista de primitivas, também em aux.
@compute @workgroup_size(16, 16)
fn cs_draw(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_id) lid: vec3<u32>) {
    let tile = wg.y * P.p0.z + wg.x;
    let start = aux[P.p0.w + 2u * tile];
    let count = aux[P.p0.w + 2u * tile + 1u];
    let x = i32((P.p0.x + wg.x) * 16u + lid.x);
    let y = i32((P.p0.y + wg.y) * 16u + lid.y);
    for (var k = 0u; k < count; k++) {
        draw_prim(aux[start + k], x, y);
    }
}
