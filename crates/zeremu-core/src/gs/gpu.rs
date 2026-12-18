//! GS na placa de vídeo (wgpu: DirectX 12 ou Vulkan no Windows, Metal no macOS).
//!
//! A memória local fica inteira num storage buffer da GPU, no mesmo layout swizzled do hardware;
//! os shaders em `gpu.wgsl` repetem o pipeline do renderizador em software. Com isso não há cache
//! de texturas: ler uma textura recém-desenhada ou recém-enviada é só ler a mesma memória.
//!
//! O [`super::Gs`] continua decodificando registradores e montando primitivas; aqui elas viram
//! uma lista de comandos (desenho, transferência, cópia, carga de CLUT) executada em ordem num
//! único envio. A CPU só recebe a memória de volta quando precisa dela: na exibição do quadro e
//! no savestate.

use super::draw::{Ctx, Frag};
use super::swizzle::*;
use super::{Vertex, bits};

pub(super) const CTX_WORDS: usize = 24;
pub(super) const PRIM_WORDS: usize = 50;
const TILE: i32 = 16;
const VRAM_BYTES: u64 = 4 << 20;
const CLUT_BYTES: u64 = 1024;
/// Maior quadro exibível: 1024x1024 RGBA.
const FRAME_BYTES: u64 = 1024 * 1024 * 4;
/// Alinhamento dos parâmetros de cada comando no buffer uniforme (offset dinâmico).
const PARAM_STRIDE: u64 = 256;
/// Páginas de 8 KiB na memória local.
const PAGES: usize = 512;

/// Envia sozinho quando a fila passa destes tamanhos.
const MAX_PRIMS: usize = 1 << 16;
const MAX_AUX: usize = 8 << 20;
const MAX_CMDS: usize = 8192;
/// Envia o que já está pronto a cada tantas primitivas, para a GPU desenhar enquanto a CPU
/// emula o resto do quadro.
const EAGER_PRIMS: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Draw,
    Write,
    Copy,
    Clut,
    Display,
}

#[derive(Clone, Copy)]
struct Cmd {
    kind: Kind,
    params: [u32; 16],
    groups: (u32, u32),
}

/// Primitivas ainda não binadas que podem ir num mesmo dispatch.
#[derive(Default)]
struct Batch {
    /// Índice da primitiva e retângulo em pixels (fim exclusivo).
    prims: Vec<(u32, [i32; 4])>,
    target: [u32; 5],
    written: Pages,
    read: Pages,
}

#[derive(Default, Clone, Copy)]
struct Pages([u64; PAGES / 64]);

impl Pages {
    fn set(&mut self, p: usize) {
        let p = p % PAGES;
        self.0[p / 64] |= 1 << (p % 64);
    }

    fn hits(&self, o: &Self) -> bool {
        self.0.iter().zip(o.0).any(|(a, b)| a & b != 0)
    }

    /// Marca as páginas de um retângulo de pixels de um buffer (`bp` em blocos).
    fn rect(&mut self, psm: u32, bp: u32, bw: u32, r: [i32; 4]) {
        let (pw, ph, per_row) = match psm {
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => (64, 64, bw),
            PSMT8 => (128, 64, (bw / 2).max(1)),
            PSMT4 => (128, 128, (bw / 2).max(1)),
            _ => (64, 32, bw),
        };
        let per_row = per_row.max(1) as usize;
        let (x0, y0) = (r[0].max(0) as usize, r[1].max(0) as usize);
        let (x1, y1) = (r[2].max(1) as usize, r[3].max(1) as usize);
        let base = (bp / 32) as usize;
        for py in y0 / ph..=(y1 - 1) / ph {
            for px in x0 / pw..=(x1 - 1) / pw {
                self.set(base + py * per_row + px);
            }
        }
    }
}

struct FrameSlot {
    buf: wgpu::Buffer,
    size: (u32, u32),
    mapped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct Sized {
    buf: wgpu::Buffer,
    cap: u64,
}

pub(crate) struct GpuGs {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    draw: wgpu::ComputePipeline,
    write: wgpu::ComputePipeline,
    copy: wgpu::ComputePipeline,
    clut: wgpu::ComputePipeline,
    display: wgpu::ComputePipeline,
    vram: wgpu::Buffer,
    clut_buf: wgpu::Buffer,
    staging: wgpu::Buffer,
    /// Quadro montado por `cs_display` e sua cópia legível pela CPU.
    frame: wgpu::Buffer,
    /// Duas cópias legíveis: uma recebe o quadro novo enquanto a outra é lida.
    frame_staging: [FrameSlot; 2],
    /// Quadro enviado no vblank anterior, ainda não lido.
    pending: Option<usize>,
    next_slot: usize,
    /// prims, ctxs, aux, params
    bufs: [Option<Sized>; 4],
    prims: Vec<u32>,
    ctxs: Vec<u32>,
    aux: Vec<u32>,
    cmds: Vec<Cmd>,
    last_ctx: Option<(u32, [u32; CTX_WORDS])>,
    batch: Batch,
    /// A próxima escrita começa outra transferência (não pode juntar com a anterior: as duas
    /// podem escrever o mesmo pixel, e num mesmo dispatch a ordem se perderia).
    new_write: bool,
    /// Nome do adaptador escolhido (DX12, Vulkan...).
    pub(crate) adapter: String,
}

impl std::fmt::Debug for GpuGs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuGs")
            .field("adapter", &self.adapter)
            .finish_non_exhaustive()
    }
}

fn storage(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

impl GpuGs {
    /// Abre a placa de vídeo de melhor desempenho; `None` se não houver nenhuma utilizável.
    pub(crate) fn new() -> Option<Self> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .ok()?;
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("zeremu-gs"),
            ..Default::default()
        }))
        .ok()?;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gs"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gs"),
            entries: &[
                storage(0, false),
                storage(1, false),
                storage(2, true),
                storage(3, true),
                storage(4, true),
                storage(6, false),
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(64),
                    },
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gs"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipe = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let (draw, write, copy, clut, display) = (
            pipe("cs_draw"),
            pipe("cs_write"),
            pipe("cs_copy"),
            pipe("cs_clut"),
            pipe("cs_display"),
        );
        let buffer = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let rw = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC;
        let vram = buffer("vram", VRAM_BYTES, rw);
        let clut_buf = buffer("clut", CLUT_BYTES, rw);
        let staging = buffer(
            "readback",
            VRAM_BYTES + CLUT_BYTES,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let frame = buffer(
            "frame",
            FRAME_BYTES,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let frame_staging = [0, 1].map(|_| FrameSlot {
            buf: buffer(
                "frame-readback",
                FRAME_BYTES,
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            ),
            size: (0, 0),
            mapped: Default::default(),
        });
        Some(Self {
            device,
            queue,
            layout,
            draw,
            write,
            copy,
            clut,
            display,
            vram,
            clut_buf,
            staging,
            frame,
            frame_staging,
            pending: None,
            next_slot: 0,
            bufs: [None, None, None, None],
            prims: Vec::new(),
            ctxs: Vec::new(),
            aux: Vec::new(),
            cmds: Vec::new(),
            last_ctx: None,
            batch: Batch::default(),
            new_write: true,
            adapter: format!("{} ({:?})", info.name, info.backend),
        })
    }

    // ---------- comandos ----------

    fn push_cmd(&mut self, kind: Kind, params: [u32; 16], groups: (u32, u32)) {
        self.close_batch();
        if self.cmds.len() >= MAX_CMDS || self.aux.len() >= MAX_AUX {
            self.flush();
        }
        self.cmds.push(Cmd {
            kind,
            params,
            groups,
        });
    }

    /// Começa uma transferência host -> memória local.
    pub(super) fn begin_write(&mut self) {
        self.new_write = true;
    }

    /// Um pixel de uma transferência host -> memória local.
    pub(super) fn write_pixel(&mut self, psm: u32, bp: u32, bw: u32, x: u32, y: u32, v: u32) {
        let same = !self.new_write
            && self.batch.prims.is_empty()
            && self.aux.len() < MAX_AUX
            && self.cmds.last().is_some_and(|c| c.kind == Kind::Write);
        if !same {
            self.new_write = false;
            // Fechar o lote (e talvez enviar) mexe em `aux`: o início dos dados vem depois.
            self.push_cmd(Kind::Write, pad([psm, bp, bw]), (0, 1));
            let off = self.aux.len() as u32;
            if let Some(c) = self.cmds.last_mut() {
                c.params[3] = off;
            }
        }
        self.aux.push(x | (y << 16));
        self.aux.push(v);
        if let Some(c) = self.cmds.last_mut() {
            c.params[4] += 1;
        }
    }

    /// Cópia retangular dentro da memória local (TRXDIR = 2).
    pub(super) fn local_copy(&mut self, src: [u32; 5], dst: [u32; 5], w: u32, h: u32) {
        let [spsm, sbp, sbw, sx, sy] = src;
        let [dpsm, dbp, dbw, dx, dy] = dst;
        if w == 0 || h == 0 {
            return;
        }
        self.push_cmd(
            Kind::Copy,
            pad([spsm, sbp, sbw, dpsm, dbp, dbw, sx, sy, dx, dy, w, h]),
            (w.div_ceil(16), h.div_ceil(16)),
        );
    }

    /// Carrega `n` entradas da CLUT a partir de `base`.
    #[expect(
        clippy::too_many_arguments,
        reason = "campos de TEX0/TEXCLUT já decodificados"
    )]
    pub(super) fn load_clut(
        &mut self,
        cbp: u32,
        fmt: u32,
        csm: u32,
        texclut: u32,
        eight: bool,
        base: u32,
        n: u32,
    ) {
        self.push_cmd(
            Kind::Clut,
            pad([cbp, fmt, csm, texclut, u32::from(eight), base, n]),
            (n.div_ceil(256), 1),
        );
    }

    // ---------- primitivas ----------

    fn ctx_index(&mut self, c: &Ctx) -> u32 {
        let w = ctx_words(c);
        if let Some((i, last)) = self.last_ctx
            && last == w
        {
            return i;
        }
        let i = (self.ctxs.len() / CTX_WORDS) as u32;
        self.ctxs.extend_from_slice(&w);
        self.last_ctx = Some((i, w));
        i
    }

    /// Acrescenta uma primitiva já recortada ao lote, abrindo outro se houver dependência.
    fn push_prim(&mut self, c: &Ctx, rect: [i32; 4], mut words: [u32; PRIM_WORDS]) {
        let target = [c.fbp, c.fbw, c.fpsm, c.zbp, c.zpsm];
        let mut written = Pages::default();
        written.rect(c.fpsm, c.fbp, c.fbw, rect);
        written.rect(c.zpsm, c.zbp, c.fbw, rect);
        let mut read = Pages::default();
        if c.tme {
            let t = c.tex0;
            let tw = 1i32 << bits(t, 26, 4).min(10);
            let th = 1i32 << bits(t, 30, 4).min(10);
            // Modos de região podem sair do tamanho declarado.
            let uw = if bits(c.clamp, 0, 2) >= 2 { 1024 } else { tw };
            let vh = if bits(c.clamp, 2, 2) >= 2 { 1024 } else { th };
            read.rect(
                bits(t, 20, 6),
                bits(t, 0, 14),
                bits(t, 14, 6).max(1),
                [0, 0, uw, vh],
            );
        }
        let b = &self.batch;
        if !b.prims.is_empty()
            && (b.target != target || read.hits(&b.written) || written.hits(&b.read))
        {
            self.close_batch();
        }
        if self.prims.len() / PRIM_WORDS >= MAX_PRIMS {
            self.flush();
        }
        words[1] = self.ctx_index(c);
        let idx = (self.prims.len() / PRIM_WORDS) as u32;
        self.prims.extend_from_slice(&words);
        let b = &mut self.batch;
        b.target = target;
        b.written
            .0
            .iter_mut()
            .zip(written.0)
            .for_each(|(a, w)| *a |= w);
        b.read.0.iter_mut().zip(read.0).for_each(|(a, r)| *a |= r);
        b.prims.push((idx, rect));
    }

    pub(super) fn point(&mut self, c: &Ctx, x: i32, y: i32, f: &Frag) {
        if x < 0 || y < 0 {
            return;
        }
        let mut w = [0u32; PRIM_WORDS];
        w[0] = 2;
        put_rect(&mut w, [x, y, x + 1, y + 1]);
        put_attrs(&mut w, 0, f);
        self.push_prim(c, [x, y, x + 1, y + 1], w);
    }

    /// Sprite já recortado em `rect`; `a`/`b` são os vértices originais.
    pub(super) fn sprite(
        &mut self,
        c: &Ctx,
        rect: [i32; 4],
        a: &Vertex,
        b: &Vertex,
        fa: &Frag,
        fb: &Frag,
    ) {
        let mut w = [0u32; PRIM_WORDS];
        w[0] = 1;
        put_rect(&mut w, rect);
        for (i, v) in [a.x, a.y, b.x, b.y].into_iter().enumerate() {
            w[17 + i] = v as u32;
        }
        put_attrs(&mut w, 0, fa);
        put_attrs(&mut w, 1, fb);
        self.push_prim(c, rect, w);
    }

    /// Triângulo já recortado em `rect` (área com sinal `area`, não nula).
    pub(super) fn triangle(
        &mut self,
        c: &Ctx,
        rect: [i32; 4],
        v: [&Vertex; 3],
        f: [&Frag; 3],
        area: i64,
    ) {
        let mut w = [0u32; PRIM_WORDS];
        put_rect(&mut w, rect);
        let (x0, y0) = (i64::from(rect[0]), i64::from(rect[1]));
        let (dw, dh) = (
            i64::from(rect[2] - rect[0] - 1),
            i64::from(rect[3] - rect[1] - 1),
        );
        let mut exact = true;
        for (e, (i, j)) in [(1, 2), (2, 0), (0, 1)].into_iter().enumerate() {
            let (p, q) = (v[i], v[j]);
            let (px, py) = (i64::from(p.x), i64::from(p.y));
            let (qx, qy) = (i64::from(q.x), i64::from(q.y));
            let a = -(qy - py) * 16;
            let b = (qx - px) * 16;
            let k = -(qx - px) * py + (qy - py) * px;
            let c0 = a * x0 + b * y0 + k;
            exact &= c0.abs() + a.abs() * dw + b.abs() * dh < 1 << 31;
            w[6 + e] = a as i32 as u32;
            w[9 + e] = b as i32 as u32;
            w[12 + e] = c0 as i32 as u32;
        }
        w[15] = (area as f32).to_bits();
        w[16] = u32::from(exact) | (u32::from(area > 0) << 1);
        for (i, p) in v.iter().enumerate() {
            w[17 + i * 2] = p.x as u32;
            w[18 + i * 2] = p.y as u32;
        }
        for (i, fr) in f.iter().enumerate() {
            put_attrs(&mut w, i, fr);
        }
        self.push_prim(c, rect, w);
    }

    /// Bina o lote atual em tiles de 16x16 e vira um comando de desenho.
    fn close_batch(&mut self) {
        let prims = std::mem::take(&mut self.batch.prims);
        self.batch = Batch::default();
        if prims.is_empty() {
            return;
        }
        let mut bb = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for (_, r) in &prims {
            bb = [
                bb[0].min(r[0]),
                bb[1].min(r[1]),
                bb[2].max(r[2]),
                bb[3].max(r[3]),
            ];
        }
        let (tx0, ty0) = (bb[0].div_euclid(TILE), bb[1].div_euclid(TILE));
        let (tx1, ty1) = ((bb[2] - 1).div_euclid(TILE), (bb[3] - 1).div_euclid(TILE));
        let (tw, th) = ((tx1 - tx0 + 1) as usize, (ty1 - ty0 + 1) as usize);
        let tiles = |r: &[i32; 4]| {
            let xs = (r[0].div_euclid(TILE) - tx0) as usize
                ..=((r[2] - 1).div_euclid(TILE) - tx0) as usize;
            let ys = (r[1].div_euclid(TILE) - ty0) as usize
                ..=((r[3] - 1).div_euclid(TILE) - ty0) as usize;
            (xs, ys)
        };
        let mut counts = vec![0u32; tw * th];
        for (_, r) in &prims {
            let (xs, ys) = tiles(r);
            for y in ys {
                for x in xs.clone() {
                    counts[y * tw + x] += 1;
                }
            }
        }
        let ranges = self.aux.len();
        let list = ranges + 2 * tw * th;
        let mut fill = Vec::with_capacity(tw * th);
        let mut at = list as u32;
        for &n in &counts {
            self.aux.push(at);
            self.aux.push(n);
            fill.push(at);
            at += n;
        }
        self.aux.resize(at as usize, 0);
        for (i, r) in &prims {
            let (xs, ys) = tiles(r);
            for y in ys {
                for x in xs.clone() {
                    let slot = &mut fill[y * tw + x];
                    self.aux[*slot as usize] = *i;
                    *slot += 1;
                }
            }
        }
        self.cmds.push(Cmd {
            kind: Kind::Draw,
            params: pad([tx0 as u32, ty0 as u32, tw as u32, ranges as u32]),
            groups: (tw as u32, th as u32),
        });
        if self.prims.len() / PRIM_WORDS >= EAGER_PRIMS {
            self.flush();
        }
    }

    // ---------- envio ----------

    fn ensure(&mut self, slot: usize, size: u64, usage: wgpu::BufferUsages) -> &wgpu::Buffer {
        let size = size.max(256).next_power_of_two();
        let fits = self.bufs[slot].as_ref().is_some_and(|s| s.cap >= size);
        if !fits {
            self.bufs[slot] = Some(Sized {
                buf: self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gs-cmds"),
                    size,
                    usage: usage | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                cap: size,
            });
        }
        &self.bufs[slot].as_ref().expect("buffer recém-criado").buf
    }

    /// Envia tudo o que está na fila para a GPU (sem esperar terminar).
    pub(crate) fn flush(&mut self) {
        self.close_batch();
        if self.cmds.is_empty() {
            return;
        }
        let mut params = vec![0u32; self.cmds.len() * (PARAM_STRIDE as usize / 4)];
        for (i, c) in self.cmds.iter().enumerate() {
            let at = i * (PARAM_STRIDE as usize / 4);
            params[at..at + 16].copy_from_slice(&c.params);
        }
        let st = wgpu::BufferUsages::STORAGE;
        let data: [(&[u32], wgpu::BufferUsages); 4] = [
            (&self.prims, st),
            (&self.ctxs, st),
            (&self.aux, st),
            (&params, wgpu::BufferUsages::UNIFORM),
        ];
        // Os vetores são emprestados enquanto os buffers crescem: copia as referências antes.
        let sizes: Vec<(u64, wgpu::BufferUsages)> = data
            .iter()
            .map(|(d, u)| ((d.len() * 4) as u64, *u))
            .collect();
        for (slot, (size, usage)) in sizes.into_iter().enumerate() {
            self.ensure(slot, size, usage);
        }
        let bufs: Vec<&wgpu::Buffer> = self
            .bufs
            .iter()
            .map(|s| &s.as_ref().expect("criado em ensure").buf)
            .collect();
        for (slot, words) in [&self.prims[..], &self.ctxs[..], &self.aux[..], &params[..]]
            .into_iter()
            .enumerate()
        {
            if !words.is_empty() {
                self.queue
                    .write_buffer(bufs[slot], 0, bytemuck::cast_slice(words));
            }
        }
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("gs"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.vram.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.clut_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: bufs[0].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: bufs[1].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: bufs[2].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: self.frame.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: bufs[3],
                        offset: 0,
                        size: wgpu::BufferSize::new(64),
                    }),
                },
            ],
        });
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("gs") });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("gs"),
                timestamp_writes: None,
            });
            for (i, c) in self.cmds.iter().enumerate() {
                let (pipe, groups) = match c.kind {
                    Kind::Draw => (&self.draw, c.groups),
                    Kind::Write => (&self.write, (c.params[4].div_ceil(256), 1)),
                    Kind::Copy => (&self.copy, c.groups),
                    Kind::Clut => (&self.clut, c.groups),
                    Kind::Display => (&self.display, c.groups),
                };
                if groups.0 == 0 || groups.1 == 0 {
                    continue;
                }
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, &bind, &[(i as u64 * PARAM_STRIDE) as u32]);
                pass.dispatch_workgroups(groups.0, groups.1, 1);
            }
        }
        self.queue.submit([enc.finish()]);
        self.prims.clear();
        self.ctxs.clear();
        self.aux.clear();
        self.cmds.clear();
        self.last_ctx = None;
    }

    /// Termina tudo e copia a memória local e a CLUT de volta para a CPU.
    pub(crate) fn read_back(&mut self, vram: &mut [u8], clut: &mut [u32; 256]) {
        self.flush();
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gs-read"),
            });
        enc.copy_buffer_to_buffer(&self.vram, 0, &self.staging, 0, VRAM_BYTES);
        enc.copy_buffer_to_buffer(&self.clut_buf, 0, &self.staging, VRAM_BYTES, CLUT_BYTES);
        self.queue.submit([enc.finish()]);
        self.staging.map_async(wgpu::MapMode::Read, .., |r| {
            if let Err(e) = r {
                tracing::error!(error = %e, "leitura da memória do GS falhou");
            }
        });
        if let Err(e) = self.device.poll(wgpu::PollType::wait_indefinitely()) {
            tracing::error!(error = %e, "GPU não terminou");
            return;
        }
        match self.staging.get_mapped_range(..) {
            Ok(view) => {
                vram.copy_from_slice(&view[..VRAM_BYTES as usize]);
                for (c, b) in clut
                    .iter_mut()
                    .zip(view[VRAM_BYTES as usize..].as_chunks::<4>().0)
                {
                    *c = u32::from_le_bytes(*b);
                }
            }
            Err(e) => tracing::error!(error = %e, "memória do GS não mapeou"),
        }
        self.staging.unmap();
    }

    /// Monta na GPU o quadro exibido e devolve (largura, altura, RGBA) de um quadro pronto.
    ///
    /// Com `latest = false` o quadro novo fica na fila e volta o do vblank anterior, então a CPU
    /// não espera a GPU terminar (um quadro de atraso). Com `latest = true` espera o novo.
    /// `src` = (fbp, fbw, psm, dbx, dby); `width`/`height` até 1024.
    pub(crate) fn display(
        &mut self,
        src: [u32; 5],
        width: u32,
        height: u32,
        latest: bool,
    ) -> (u32, u32, Vec<u8>) {
        let [fbp, fbw, psm, dbx, dby] = src;
        let bytes = u64::from(width) * u64::from(height) * 4;
        debug_assert!(bytes <= FRAME_BYTES);
        self.push_cmd(
            Kind::Display,
            pad([fbp, fbw, psm, dbx, dby, width, height]),
            (width.div_ceil(16), height.div_ceil(16)),
        );
        self.flush();
        let slot = self.next_slot;
        self.next_slot ^= 1;
        let s = &mut self.frame_staging[slot];
        s.size = (width, height);
        s.mapped.store(false, std::sync::atomic::Ordering::Release);
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gs-frame"),
            });
        enc.copy_buffer_to_buffer(&self.frame, 0, &s.buf, 0, bytes);
        self.queue.submit([enc.finish()]);
        let done = s.mapped.clone();
        s.buf
            .map_async(wgpu::MapMode::Read, ..bytes, move |r| match r {
                Ok(()) => done.store(true, std::sync::atomic::Ordering::Release),
                Err(e) => tracing::error!(error = %e, "leitura do quadro falhou"),
            });
        let take = match self.pending.replace(slot) {
            Some(prev) if !latest => prev,
            prev => {
                // Quer o mais novo: o anterior (se houver) só é descartado.
                if let Some(p) = prev {
                    self.read_slot(p);
                }
                self.pending = None;
                slot
            }
        };
        self.read_slot(take)
    }

    /// Espera a cópia de `slot` ficar legível, lê e libera.
    fn read_slot(&mut self, slot: usize) -> (u32, u32, Vec<u8>) {
        let s = &self.frame_staging[slot];
        let (w, h) = s.size;
        let bytes = u64::from(w) * u64::from(h) * 4;
        let mut rgba = vec![0u8; bytes as usize];
        if !s.mapped.load(std::sync::atomic::Ordering::Acquire)
            && let Err(e) = self.device.poll(wgpu::PollType::wait_indefinitely())
        {
            tracing::error!(error = %e, "GPU não terminou");
            return (w, h, rgba);
        }
        match s.buf.get_mapped_range(..bytes) {
            Ok(view) => rgba.copy_from_slice(&view),
            Err(e) => tracing::error!(error = %e, "quadro não mapeou"),
        }
        s.buf.unmap();
        (w, h, rgba)
    }

    /// Substitui a memória local e a CLUT da GPU pelas da CPU (ao ligar ou carregar estado).
    pub(crate) fn upload(&mut self, vram: &[u8], clut: &[u32; 256]) {
        self.flush();
        self.queue.write_buffer(&self.vram, 0, vram);
        self.queue
            .write_buffer(&self.clut_buf, 0, bytemuck::cast_slice(clut));
    }
}

fn pad<const N: usize>(v: [u32; N]) -> [u32; 16] {
    let mut out = [0; 16];
    out[..N].copy_from_slice(&v);
    out
}

fn put_rect(w: &mut [u32; PRIM_WORDS], r: [i32; 4]) {
    for (i, v) in r.into_iter().enumerate() {
        w[2 + i] = v as u32;
    }
}

/// Atributos de um vértice (profundidade inteira).
fn put_attrs(w: &mut [u32; PRIM_WORDS], v: usize, f: &Frag) {
    let base = 23 + v * 9;
    for (i, c) in f.rgba.iter().enumerate() {
        w[base + i] = c.to_bits();
    }
    w[base + 4] = f.z.clamp(0.0, f64::from(u32::MAX)) as u32;
    w[base + 5] = f.s.to_bits();
    w[base + 6] = f.t.to_bits();
    w[base + 7] = f.q.to_bits();
    w[base + 8] = f.fog.to_bits();
}

fn ctx_words(c: &Ctx) -> [u32; CTX_WORDS] {
    let flags = [
        c.zmsk, c.abe, c.pabe, c.colclamp, c.fba, c.iip, c.tme, c.fge, c.fst, c.linear, c.clut16,
    ]
    .iter()
    .enumerate()
    .fold(0u32, |acc, (i, &b)| acc | (u32::from(b) << i));
    let lo = |v: u64| v as u32;
    let hi = |v: u64| (v >> 32) as u32;
    [
        c.fbp,
        c.fbw,
        c.fpsm,
        c.fbmsk,
        c.zbp,
        c.zpsm,
        flags,
        lo(c.test),
        lo(c.alpha),
        hi(c.alpha),
        lo(c.tex0),
        hi(c.tex0),
        lo(c.clamp),
        hi(c.clamp),
        lo(c.texa),
        hi(c.texa),
        lo(c.fogcol),
        c.sc[0] as u32,
        c.sc[1] as u32,
        c.sc[2] as u32,
        c.sc[3] as u32,
        1 << bits(c.tex0, 26, 4).min(10),
        1 << bits(c.tex0, 30, 4).min(10),
        0,
    ]
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn lcg(s: &mut u64) -> u64 {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *s
    }

    fn upload(
        gs: &mut Gs,
        seed: &mut u64,
        psm: u32,
        bp: u32,
        bw: u32,
        xy: (u32, u32),
        wh: (u32, u32),
    ) {
        gs.write_reg(
            BITBLTBUF,
            (u64::from(bp) << 32) | (u64::from(bw) << 48) | (u64::from(psm) << 56),
        );
        gs.write_reg(TRXPOS, (u64::from(xy.0) << 32) | (u64::from(xy.1) << 48));
        gs.write_reg(TRXREG, u64::from(wh.0) | (u64::from(wh.1) << 32));
        gs.write_reg(TRXDIR, 0);
        let bpp = u64::from(bpp(psm));
        for _ in 0..(u64::from(wh.0 * wh.1) * bpp).div_ceil(64) {
            gs.write_reg(HWREG, lcg(seed));
        }
    }

    fn xyz(x: u32, y: u32, z: u32) -> u64 {
        u64::from(x) | (u64::from(y) << 16) | (u64::from(z) << 32)
    }

    fn rgba(r: u8, g: u8, b: u8, a: u8) -> u64 {
        u64::from(u32::from_le_bytes([r, g, b, a])) | (u64::from(1.0f32.to_bits()) << 32)
    }

    /// Transferências em todos os formatos, CLUT, cópia local e sprites com textura e mistura.
    fn exact_scene(gs: &mut Gs) {
        let mut seed = 7;
        upload(gs, &mut seed, PSMCT32, 0x200, 1, (0, 0), (16, 16));
        for (k, psm) in [
            PSMCT32, PSMCT24, PSMCT16, PSMCT16S, PSMT8, PSMT4, PSMT8H, PSMT4HL, PSMT4HH, PSMZ32,
            PSMZ16,
        ]
        .into_iter()
        .enumerate()
        {
            upload(
                gs,
                &mut seed,
                psm,
                0x400 + k as u32 * 0x200,
                2,
                (3, 1),
                (40, 24),
            );
        }
        // Cópia local de um pedaço de CT32 para CT16.
        gs.write_reg(
            BITBLTBUF,
            0x400 | (2 << 16) | (0x3000u64 << 32) | (2 << 48) | (u64::from(PSMCT16) << 56),
        );
        gs.write_reg(TRXPOS, 2 | (3 << 16) | (5u64 << 32) | (7 << 48));
        gs.write_reg(TRXREG, 30 | (20u64 << 32));
        gs.write_reg(TRXDIR, 2);

        gs.write_reg(PRMODECONT, 1);
        gs.write_reg(SCISSOR_1, (127 << 16) | (127 << 48));
        gs.write_reg(FRAME_1, 2 << 16);
        gs.write_reg(TEST_1, 0);
        for (psm, tbp, cld) in [
            (PSMT8, 0x400u32 + 4 * 0x200, 1u64),
            (PSMT4, 0x400 + 5 * 0x200, 1),
            (PSMCT16, 0x400 + 2 * 0x200, 0),
            (PSMCT24, 0x400 + 0x200, 0),
            (PSMCT32, 0x400, 0),
            (PSMT8H, 0x400 + 6 * 0x200, 1),
            (PSMT4HL, 0x400 + 7 * 0x200, 1),
            (PSMT4HH, 0x400 + 8 * 0x200, 1),
        ] {
            let tex0 = u64::from(tbp)
                | (2 << 14)
                | (u64::from(psm) << 20)
                | (6 << 26)
                | (5 << 30)
                | (1 << 34)
                | (0x200u64 << 37)
                | (cld << 61);
            gs.write_reg(TEX0_1, tex0);
            gs.write_reg(ALPHA_1, 0x44);
            gs.write_reg(PRIM, 6 | (1 << 4) | (1 << 6) | (1 << 8));
            gs.write_reg(RGBAQ, rgba(200, 100, 50, 0x60));
            gs.write_reg(UV, 0);
            gs.write_reg(XYZ2, xyz(16 * 3 + 8, 16 * 2, 0));
            gs.write_reg(UV, (40 * 16) | ((30 * 16) << 16));
            gs.write_reg(XYZ2, xyz(16 * 90, 16 * 70, 0));
        }
        // Framebuffer de 16 bits com máscara.
        gs.write_reg(
            FRAME_1,
            0x40 | (2 << 16) | (u64::from(PSMCT16) << 24) | (0x0000_00F8u64 << 32),
        );
        gs.write_reg(PRIM, 6);
        gs.write_reg(RGBAQ, rgba(255, 128, 64, 0x80));
        gs.write_reg(XYZ2, xyz(16 * 5, 16 * 5, 0));
        gs.write_reg(XYZ2, xyz(16 * 77, 16 * 33, 0));
    }

    /// Triângulos Gouraud com profundidade e névoa.
    fn triangle_scene(gs: &mut Gs) {
        gs.write_reg(PRMODECONT, 1);
        gs.write_reg(SCISSOR_1, (127 << 16) | (127 << 48));
        gs.write_reg(FRAME_1, 2 << 16);
        gs.write_reg(ZBUF_1, 0x40 | (1 << 24));
        gs.write_reg(TEST_1, (1 << 16) | (2 << 17));
        gs.write_reg(FOGCOL, 0x30_60_90);
        let mut seed = 3;
        for _ in 0..40 {
            gs.write_reg(PRIM, 3 | (1 << 3) | (1 << 5));
            for _ in 0..3 {
                let r = lcg(&mut seed);
                gs.write_reg(RGBAQ, rgba(r as u8, (r >> 8) as u8, (r >> 16) as u8, 0x80));
                gs.write_reg(FOG, (r >> 24 & 0xFF) << 56);
                let (x, y) = ((r >> 32) as u32 % (130 * 16), (r >> 48) as u32 % (130 * 16));
                gs.write_reg(XYZ2, xyz(x, y, (r >> 40) as u32 & 0xFF_FFFF));
            }
        }
        // Triângulos com textura em perspectiva (STQ), CLUT de 8 bits e filtro bilinear.
        let mut tseed = 11;
        upload(gs, &mut tseed, PSMCT32, 0x200, 1, (0, 0), (16, 16));
        upload(gs, &mut tseed, PSMT8, 0x1000, 2, (0, 0), (64, 64));
        gs.write_reg(TEST_1, 0);
        gs.write_reg(
            TEX0_1,
            0x1000
                | (2 << 14)
                | (u64::from(PSMT8) << 20)
                | (6 << 26)
                | (6 << 30)
                | (1 << 34)
                | (0x200u64 << 37)
                | (1 << 61),
        );
        gs.write_reg(TEX1_1, 1 << 5);
        for k in 0..20u32 {
            gs.write_reg(PRIM, 3 | (1 << 4));
            for _ in 0..3 {
                let r = lcg(&mut seed);
                let (sv, tv, q) = (
                    (r & 0xFF) as f32 / 255.0,
                    (r >> 8 & 0xFF) as f32 / 255.0,
                    0.5 + (r >> 16 & 0xFF) as f32 / 255.0,
                );
                gs.write_reg(
                    ST,
                    u64::from((sv * q).to_bits()) | (u64::from((tv * q).to_bits()) << 32),
                );
                gs.write_reg(
                    RGBAQ,
                    u64::from(u32::from_le_bytes([128, 128, 128, 0x80]))
                        | (u64::from(q.to_bits()) << 32),
                );
                let (x, y) = ((r >> 32) as u32 % (130 * 16), (r >> 48) as u32 % (130 * 16));
                gs.write_reg(XYZ2, xyz(x, y, k));
            }
        }
        gs.write_reg(TEX1_1, 0);
    }

    fn run(scene: fn(&mut Gs)) -> Option<(Gs, Gs)> {
        let mut gpu = Gs::default();
        gpu.enable_gpu()?;
        scene(&mut gpu);
        gpu.sync();
        let mut soft = Gs::default();
        scene(&mut soft);
        Some((soft, gpu))
    }

    fn tex_only(gs: &mut Gs) {
        gs.write_reg(PRMODECONT, 1);
        gs.write_reg(SCISSOR_1, (127 << 16) | (127 << 48));
        gs.write_reg(FRAME_1, 2 << 16);
        gs.write_reg(ZBUF_1, 0x40 | (1 << 24));
        gs.write_reg(TEST_1, (1 << 16) | (2 << 17));
        gs.write_reg(PRIM, 6);
        gs.write_reg(XYZ2, 0);
        gs.write_reg(XYZ2, 16 | (16 << 16));
        gs.write_reg(TEST_1, 0);
        let mut seed = 3;
        let mut tseed = 11;
        upload(gs, &mut tseed, PSMCT32, 0x200, 1, (0, 0), (16, 16));
        upload(gs, &mut tseed, PSMT8, 0x1000, 2, (0, 0), (64, 64));
        gs.write_reg(
            TEX0_1,
            0x1000
                | (2 << 14)
                | (u64::from(PSMT8) << 20)
                | (6 << 26)
                | (6 << 30)
                | (1 << 34)
                | (0x200u64 << 37)
                | (1 << 61),
        );
        for k in 0..20u32 {
            gs.write_reg(PRIM, 3 | (1 << 4));
            for _ in 0..3 {
                let r = lcg(&mut seed);
                let (sv, tv, q) = (
                    (r & 0xFF) as f32 / 255.0,
                    (r >> 8 & 0xFF) as f32 / 255.0,
                    0.5 + (r >> 16 & 0xFF) as f32 / 255.0,
                );
                gs.write_reg(
                    ST,
                    u64::from((sv * q).to_bits()) | (u64::from((tv * q).to_bits()) << 32),
                );
                gs.write_reg(
                    RGBAQ,
                    u64::from(u32::from_le_bytes([128, 128, 128, 0x80]))
                        | (u64::from(q.to_bits()) << 32),
                );
                let (x, y) = ((r >> 32) as u32 % (130 * 16), (r >> 48) as u32 % (130 * 16));
                gs.write_reg(XYZ2, xyz(x, y, k));
            }
        }
    }

    #[test]
    fn displayed_frame_matches_software_in_32_and_16_bits() {
        let Some((mut soft, mut gpu)) = run(exact_scene) else {
            return;
        };
        // 32 bits em fbp 0, depois 16 bits em fbp 0x40 (blocos) = página 2, com deslocamento.
        for (dispfb, display) in [
            (2u64 << 9, (99u64 << 32) | (79u64 << 44)),
            (
                2 | (2 << 9) | (u64::from(PSMCT16) << 15) | (3u64 << 32) | (5u64 << 43),
                (60u64 << 32) | (40u64 << 44),
            ),
        ] {
            for gs in [&mut soft, &mut gpu] {
                gs.pregs[0] = 1;
                gs.pregs[7] = dispfb;
                gs.pregs[8] = display;
            }
            let (a, b) = (
                soft.display_frame().expect("quadro"),
                gpu.display_frame_now().expect("quadro"),
            );
            assert_eq!((a.width, a.height), (b.width, b.height));
            assert!(a.rgba == b.rgba, "quadro diferente (dispfb {dispfb:#x})");
        }
    }

    #[test]
    fn uploads_after_a_draw_land_where_the_software_puts_them() {
        let Some((soft, gpu)) = run(tex_only) else {
            return;
        };
        let mut n = 0;
        for y in 0..128 {
            for x in 0..128 {
                let (a, b) = (
                    soft.read_pixel(PSMCT32, 0, 2, x, y),
                    gpu.read_pixel(PSMCT32, 0, 2, x, y),
                );
                if a != b {
                    n += 1;
                }
            }
        }
        assert_eq!(n, 0, "{n} pixels diferentes");
    }

    #[test]
    fn gpu_matches_software_bit_for_bit_on_transfers_clut_copies_and_sprites() {
        let Some((soft, gpu)) = run(exact_scene) else {
            eprintln!("sem GPU; teste pulado");
            return;
        };
        let diff: Vec<usize> = (0..soft.vram.len())
            .filter(|&i| soft.vram[i] != gpu.vram[i])
            .collect();
        assert!(
            diff.is_empty(),
            "{} bytes diferentes, primeiro em {:#x}",
            diff.len(),
            diff[0]
        );
        assert_eq!(soft.clut, gpu.clut);
        assert!(soft.vram.iter().any(|&b| b != 0));
    }

    #[test]
    fn gpu_triangles_match_software_up_to_rounding() {
        let Some((soft, gpu)) = run(triangle_scene) else {
            eprintln!("sem GPU; teste pulado");
            return;
        };
        let (mut cd, mut zd, mut zmax, mut cmax) = (0, 0, 0i64, 0i64);
        for y in 0..128 {
            for x in 0..128 {
                let (a, b) = (
                    soft.read_pixel(PSMCT32, 0, 2, x, y),
                    gpu.read_pixel(PSMCT32, 0, 2, x, y),
                );
                if a != b {
                    cd += 1;
                    for k in 0..4 {
                        cmax = cmax.max(
                            (i64::from(a >> (8 * k) & 0xFF) - i64::from(b >> (8 * k) & 0xFF)).abs(),
                        );
                    }
                    if cd < 6 {
                        eprintln!("cor {x},{y}: {a:08x} {b:08x}");
                    }
                }
                let (a, b) = (
                    soft.read_pixel(PSMZ24, 0x40 * 32, 2, x, y),
                    gpu.read_pixel(PSMZ24, 0x40 * 32, 2, x, y),
                );
                if a != b {
                    zd += 1;
                    zmax = zmax.max((i64::from(a) - i64::from(b)).abs());
                    if zd < 6 {
                        eprintln!("z {x},{y}: {a:06x} {b:06x}");
                    }
                }
            }
        }
        eprintln!("cor diferente {cd} (máx {cmax}), z diferente {zd} (máx {zmax})");
        // A GPU calcula em f32 (com FMA e divisão aproximada): a cor deve bater e a
        // profundidade pode escorregar uma ou duas unidades em deslocamentos grandes.
        assert!(
            cd * 200 < 128 * 128 && cmax <= 1,
            "cor: {cd} pixels, máx {cmax}"
        );
        assert!(zmax <= 4, "z: {zd} pixels, máx {zmax}");
        assert!(soft.vram.iter().filter(|&&b| b != 0).count() > 10_000);
    }
}
