//! IPU: o decodificador de MPEG-2 do PS2.
//!
//! O EE manda o fluxo de bits pelo DMA4 (para a IPU) e lê o resultado pelo DMA3 (da IPU). Entre
//! os dois, o jogo dá comandos em `IPU_CMD`: decodificar um fatia intra inteira (IDEC), um bloco
//! de macroblocos (BDEC), um código de tamanho variável (VDEC), pular bits (FDEC), carregar as
//! matrizes de quantização (SETIQ) ou converter cor (CSC/PACK).
//!
//! Aqui o fluxo de bits é um buffer sem limite (não há FIFO de 8 quadwords) e os comandos rodam
//! na hora. Um comando que precisa de mais dados do que chegaram fica pendente e recomeça do
//! último macroblock quando o DMA entrega mais. A decodificação de blocos (VLC, quantização
//! inversa, IDCT) vem do crate `oxideav-mpeg12video`; o resto — comandos, registradores e
//! conversão YCbCr→RGB — é daqui.

use oxideav_core::bits::{BitReader, BitWriter};
use oxideav_mpeg12video::Result as MpegResult;
use oxideav_mpeg12video::coded_block_pattern::CodedBlockPattern;
use oxideav_mpeg12video::dequantize::{IntraDcPredictors, finalise_intra_macroblock};
use oxideav_mpeg12video::macroblock_type::MacroblockType;
use oxideav_mpeg12video::mb_address_increment::{MbAddressIncrement, MbAddressIncrementContext};
use oxideav_mpeg12video::motion_vector::encode_motion_component;
use oxideav_mpeg12video::mpeg1_block_decoder::{decode_intra_block, decode_non_intra_block};
use oxideav_mpeg12video::mpeg2_block_dc::{ColourComponent, DcPredictors};
use oxideav_mpeg12video::idct::idct_8x8_from_i32;
use oxideav_mpeg12video::mpeg2_block_dc::decode_dc_block;
use oxideav_mpeg12video::mpeg2_block_decoder::BlockContext;
use oxideav_mpeg12video::mpeg2_dct_coeff::{
    CoefficientPosition, DctCoeff, DctCoeffStep, TableSelection,
};
use oxideav_mpeg12video::mpeg2_dequantize::{
    BlockCoding, DEFAULT_NON_INTRA_WEIGHT, inverse_quantise_block, quantiser_scale,
};
use oxideav_mpeg12video::mpeg2_inverse_scan::{apply_inverse_scan, inverse_scan_table};
use oxideav_mpeg12video::picture_header::PictureCodingType;
use oxideav_mpeg12video::sequence_extension::ChromaFormat;

// Flags de tipo de macroblock devolvidos pelo VDEC (mesma numeração do libmpeg2).
const MB_INTRA: u32 = 1;
const MB_PATTERN: u32 = 2;
const MB_BACKWARD: u32 = 4;
const MB_FORWARD: u32 = 8;
const MB_QUANT: u32 = 16;

/// Bits do `IPU_CTRL` que o jogo pode escrever (IDP, AS, IVF, QST, MP1, PCT).
const CTRL_WRITABLE: u32 = 0x07F3_0000;
const CTRL_RST: u32 = 1 << 30;

/// Sem dados suficientes, recomeçamos depois: abaixo disto um erro de leitura é "falta dado".
/// Um macrobloco com quantização fina e só códigos de escape (24 bits por coeficiente) passa
/// de 9000 bits, então o limite fica bem acima disso.
const LOW_WATER_BITS: usize = 32768;

/// Matriz default de quantização intra (zig-zag já aplicado: ordem natural).
const DEFAULT_INTRA: [[u8; 8]; 8] = oxideav_mpeg12video::dequantize::DEFAULT_INTRA_QUANT;

type Matrix = [[u8; 8]; 8];

/// Campos de `IPU_CTRL` que valem para os blocos de um macroblock.
#[derive(Clone, Copy)]
struct Picture {
    mp1: bool,
    ivf: bool,
    alt: bool,
    idp: u8,
    qst: bool,
}

/// Estado de predição de DC das duas variantes (MPEG-2 e MPEG-1).
struct DcState<'a> {
    m2: &'a mut DcPredictors,
    m1: &'a mut IntraDcPredictors,
    /// Endereço do macroblock (só o MPEG-1 usa).
    addr: i32,
}

impl Picture {
    fn block_ctx(self, qsc: u32) -> MpegResult<BlockContext> {
        Ok(BlockContext {
            intra_vlc_format: self.ivf,
            alternate_scan: self.alt,
            intra_dc_precision: self.idp,
            quantiser_scale_value: quantiser_scale(qsc.clamp(1, 31) as u8, self.qst)?,
        })
    }

    /// Lê seis blocos (os que o `cbp` marca) com a matriz de pesos dada.
    fn read_blocks(
        self,
        r: &mut BitReader<'_>,
        qsc: u32,
        dc: DcState<'_>,
        intra: bool,
        cbp: u32,
        weight: &Matrix,
    ) -> MpegResult<[[[i16; 8]; 8]; 6]> {
        let mut out = [[[0i16; 8]; 8]; 6];
        let ctx = if self.mp1 {
            None
        } else {
            Some(self.block_ctx(qsc)?)
        };
        let qs1 = qsc.clamp(1, 31) as u8;
        for (i, blk) in out.iter_mut().enumerate() {
            if cbp & (1 << (5 - i)) == 0 {
                continue;
            }
            *blk = match &ctx {
                None if intra => decode_intra_block(r, i as u8, qs1, weight, dc.m1, dc.addr)?.f_pel,
                None => decode_non_intra_block(r, qs1, weight)?.f_pel,
                Some(ctx) => {
                    let comp = match i {
                        0..=3 => ColourComponent::Y,
                        4 => ColourComponent::Cb,
                        _ => ColourComponent::Cr,
                    };
                    decode_block(r, ctx, dc.m2, comp, intra, weight)?
                }
            };
        }
        if self.mp1 && intra {
            finalise_intra_macroblock(dc.m1, dc.addr);
        }
        Ok(out)
    }
}

/// Um bloco MPEG-2 (§7.2–7.5) como o hardware o lê: um coeficiente que passaria da posição 63
/// encerra o bloco, e os 2 bits do lugar do fim de bloco são consumidos (como o libmpeg2, que os
/// emuladores seguem). O decodificador estrito do crate rejeitaria o macroblock inteiro, e o
/// jogo ficaria esperando a saída do BDEC para sempre.
fn decode_block(
    r: &mut BitReader<'_>,
    ctx: &BlockContext,
    dc: &mut DcPredictors,
    comp: ColourComponent,
    intra: bool,
    weight: &Matrix,
) -> MpegResult<[[i16; 8]; 8]> {
    let mut qfs = [0i16; 64];
    let mut i = 0usize;
    let mut position = CoefficientPosition::First;
    if intra {
        qfs[0] = decode_dc_block(r, dc, comp)?.qfs_zero as i16;
        i = 1;
        position = CoefficientPosition::Next;
    }
    let table = TableSelection::from_context(ctx.intra_vlc_format, intra);
    loop {
        let before = *r;
        let step = DctCoeffStep::parse(r, table, position)?;
        match step.symbol {
            DctCoeff::RunLevel {
                run, signed_level, ..
            } => {
                i += usize::from(run);
                if i >= 64 {
                    *r = before;
                    r.skip(2).map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
                    break;
                }
                qfs[i] = signed_level;
                i += 1;
                position = CoefficientPosition::Next;
            }
            DctCoeff::EndOfBlock => break,
        }
    }
    let qf = apply_inverse_scan(&qfs, ctx.alternate_scan).map(|row| row.map(i32::from));
    let coding = if intra {
        BlockCoding::Intra
    } else {
        BlockCoding::NonIntra
    };
    let dc_mult = 8 >> ctx.intra_dc_precision.min(3);
    let f = inverse_quantise_block(&qf, coding, weight, ctx.quantiser_scale_value, dc_mult);
    Ok(idct_8x8_from_i32(&f))
}

/// Resultado de tentar um comando.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Done,
    NeedMore,
}

/// Comando em andamento (esperando dados).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Pending {
    cmd: u32,
    /// Os bits a pular (FB) já foram pulados.
    started: bool,
    /// Macroblocks já feitos (IDEC) ou ainda por fazer (CSC/PACK).
    mbs: u32,
}

/// Um macroblock 4:2:0 de amostras com sinal.
struct Mb {
    y: [[i16; 16]; 16],
    cb: [[i16; 8]; 8],
    cr: [[i16; 8]; 8],
}

impl Mb {
    fn new() -> Self {
        Self {
            y: [[0; 16]; 16],
            cb: [[0; 8]; 8],
            cr: [[0; 8]; 8],
        }
    }

    /// Coloca os seis blocos 8x8 (Y0 Y1 Y2 Y3 Cb Cr); com `field`, os blocos de baixo
    /// ocupam as linhas ímpares.
    fn place(&mut self, blocks: &[[[i16; 8]; 8]; 6], field: bool) {
        for (i, b) in blocks.iter().enumerate() {
            match i {
                0..=3 => {
                    let (bx, by) = ((i & 1) * 8, (i >> 1) * 8);
                    for (r, row) in b.iter().enumerate() {
                        let y = if field { r * 2 + (i >> 1) } else { by + r };
                        self.y[y][bx..bx + 8].copy_from_slice(row);
                    }
                }
                4 => self.cb = *b,
                _ => self.cr = *b,
            }
        }
    }

    fn clamped(&self) -> ([u8; 256], [u8; 64], [u8; 64]) {
        let px = |v: i16| v.clamp(0, 255) as u8;
        let mut y = [0u8; 256];
        let mut cb = [0u8; 64];
        let mut cr = [0u8; 64];
        for (i, v) in self.y.iter().flatten().enumerate() {
            y[i] = px(*v);
        }
        for (i, v) in self.cb.iter().flatten().enumerate() {
            cb[i] = px(*v);
        }
        for (i, v) in self.cr.iter().flatten().enumerate() {
            cr[i] = px(*v);
        }
        (y, cb, cr)
    }
}

/// YCbCr 4:2:0 -> RGB (BT.601, faixa limitada), alfa fixo 0x40.
fn csc(y: &[u8; 256], cb: &[u8; 64], cr: &[u8; 64], rgb16: bool, out: &mut Vec<u8>) {
    for row in 0..16 {
        for col in 0..16 {
            let c = (row / 2) * 8 + col / 2;
            let luma = 0x95 * (i32::from(y[row * 16 + col]) - 16).max(0);
            let u = i32::from(cb[c]) - 128;
            let v = i32::from(cr[c]) - 128;
            let r = ((luma + 0xCC * v) >> 7).clamp(0, 255) as u32;
            let g = ((luma - 0x68 * v - 0x32 * u) >> 7).clamp(0, 255) as u32;
            let b = ((luma + 0x102 * u) >> 7).clamp(0, 255) as u32;
            if rgb16 {
                let p = (r >> 3) | ((g >> 3) << 5) | ((b >> 3) << 10) | 0x8000;
                out.extend_from_slice(&(p as u16).to_le_bytes());
            } else {
                out.extend_from_slice(&(r | (g << 8) | (b << 16) | (0x40 << 24)).to_le_bytes());
            }
        }
    }
}

/// Código de tamanho variável de `motion_code` (tabela B-10), montado pelo codificador do crate.
fn motion_table() -> Vec<(i32, u32, u32)> {
    (-16..=16)
        .map(|d| {
            let mut bw = BitWriter::new();
            encode_motion_component(&mut bw, d, 1);
            let len = bw.bit_position() as u32;
            let bytes = bw.finish();
            let mut word = 0u32;
            for i in 0..4 {
                word = (word << 8) | u32::from(bytes.get(i).copied().unwrap_or(0));
            }
            (d, word >> (32 - len), len)
        })
        .collect()
}

/// Espelho de [`DcPredictors`] para o savestate.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "DcPredictors")]
struct DcPredictorsDef {
    luma: i32,
    cb: i32,
    cr: i32,
    intra_dc_precision: u8,
}

/// Espelho de [`IntraDcPredictors`] para o savestate.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "IntraDcPredictors")]
struct IntraDcPredictorsDef {
    y_past: i32,
    cb_past: i32,
    cr_past: i32,
    past_intra_address: i32,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Ipu {
    input: Vec<u8>,
    /// Posição de leitura em bits dentro de `input`.
    pos: usize,
    out: Vec<u8>,
    out_pos: usize,
    ctrl: u32,
    cbp: u32,
    ecd: bool,
    scd: bool,
    cmd_data: u32,
    pending: Option<Pending>,
    iq: Matrix,
    niq: Matrix,
    vq: [u16; 16],
    th: (u32, u32),
    #[serde(with = "DcPredictorsDef")]
    dc: DcPredictors,
    #[serde(with = "IntraDcPredictorsDef")]
    dc1: IntraDcPredictors,
    /// Endereço de macroblock corrente (MPEG-1).
    mba1: i32,
    motion: Vec<(i32, u32, u32)>,
    /// Comandos e macroblocks vistos (depuração).
    /// Comandos, macroblocks convertidos e BDEC feitos (depuração).
    stats: [u64; 3],
    /// Palavras da FIFO de entrada direta (0x10007010) esperando fechar um quadword.
    in_fifo: [u32; 4],
    /// Quadword da FIFO de saída direta (0x10007000) sendo lido palavra a palavra.
    out_fifo: [u32; 4],
}

impl Ipu {
    /// Resumo do estado (depuração).
    pub(crate) fn debug(&self) -> String {
        format!(
            "IPU ctrl={:x} cmds={:?} pendente={:?} entrada={}B pos={} saída={}B lida={}",
            self.read_ctrl(),
            self.stats,
            self.pending.map(|p| p.cmd),
            self.input.len(),
            self.pos,
            self.out.len(),
            self.out_pos
        )
    }
}

impl Default for Ipu {
    fn default() -> Self {
        Self {
            input: Vec::new(),
            pos: 0,
            out: Vec::new(),
            out_pos: 0,
            ctrl: 0,
            cbp: 0,
            ecd: false,
            scd: false,
            cmd_data: 0,
            pending: None,
            iq: DEFAULT_INTRA,
            niq: DEFAULT_NON_INTRA_WEIGHT,
            vq: [0; 16],
            th: (0, 0),
            dc: DcPredictors::new(0).expect("precisão 0 é válida"),
            dc1: IntraDcPredictors::at_slice_start(),
            mba1: 0,
            motion: motion_table(),
            stats: [0; 3],
            in_fifo: [0; 4],
            out_fifo: [0; 4],
        }
    }
}

impl Ipu {
    fn idp(&self) -> u8 {
        ((self.ctrl >> 16) & 3) as u8
    }
    fn alt_scan(&self) -> bool {
        self.ctrl & (1 << 20) != 0
    }
    fn ivf(&self) -> bool {
        self.ctrl & (1 << 21) != 0
    }
    fn qst(&self) -> bool {
        self.ctrl & (1 << 22) != 0
    }
    fn pct(&self) -> PictureCodingType {
        match (self.ctrl >> 24) & 7 {
            2 => PictureCodingType::Predictive,
            3 => PictureCodingType::Bidirectional,
            _ => PictureCodingType::Intra,
        }
    }

    fn total_bits(&self) -> usize {
        self.input.len() * 8
    }

    fn remaining_bits(&self) -> usize {
        self.total_bits().saturating_sub(self.pos)
    }

    fn reset_dc(&mut self) {
        self.dc = DcPredictors::new(self.idp()).expect("precisão de 2 bits é válida");
        self.dc1 = IntraDcPredictors::at_slice_start();
        self.mba1 = 0;
    }

    // ---- registradores ------------------------------------------------------------------

    pub(crate) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Quadwords carregados e ainda não totalmente lidos (o que tem a cabeça do fluxo incluso).
    fn unconsumed_qwords(&self) -> usize {
        (self.input.len() / 16).saturating_sub(self.pos / 128)
    }

    /// (IFC, FP): quadwords na FIFO e na janela de 128 bits (até 2) da IPU.
    fn fifo_levels(&self) -> (u32, u32) {
        let n = self.unconsumed_qwords();
        let fp = n.min(2);
        ((n - fp).min(8) as u32, fp as u32)
    }

    /// Quanto o DMA4 ainda pode entregar: a IPU guarda no máximo 10 quadwords (FIFO + janela).
    pub(crate) fn space_qwords(&self) -> usize {
        let free = 10usize.saturating_sub(self.unconsumed_qwords());
        // Um comando esperando dados consome a FIFO aos poucos no hardware (o CSC precisa de
        // 24 qwords por macrobloco, um macrobloco do BDEC pode passar de 10): continua
        // entregando um qword por vez até ele terminar.
        if self.pending.is_some() { free.max(1) } else { free }
    }

    pub(crate) fn read_ctrl(&self) -> u32 {
        let ifc = self.fifo_levels().0;
        let ofc = (self.out_qwords()).min(8) as u32;
        ifc | (ofc << 4)
            | (self.cbp << 8)
            | (u32::from(self.ecd) << 14)
            | (u32::from(self.scd) << 15)
            | (self.ctrl & CTRL_WRITABLE)
            | (u32::from(self.busy()) << 31)
    }

    pub(crate) fn write_ctrl(&mut self, v: u32) {
        self.ctrl = v & CTRL_WRITABLE;
        if v & CTRL_RST != 0 {
            self.reset();
        }
    }

    pub(crate) fn read_bp(&self) -> u32 {
        let bp = (self.pos % 128) as u32;
        let (ifc, fp) = self.fifo_levels();
        bp | (ifc << 8) | (fp << 16)
    }

    /// Os próximos 32 bits do fluxo.
    pub(crate) fn top(&self) -> u32 {
        self.peek(32)
    }

    pub(crate) fn read_cmd(&self) -> u32 {
        self.cmd_data
    }

    fn reset(&mut self) {
        self.input.clear();
        self.pos = 0;
        self.out.clear();
        self.out_pos = 0;
        self.pending = None;
        self.cmd_data = 0;
        self.cbp = 0;
        self.ecd = false;
        self.scd = false;
        self.reset_dc();
    }

    fn peek(&self, n: u32) -> u32 {
        let mut v = 0u64;
        for i in 0..n as usize {
            let p = self.pos + i;
            let byte = self.input.get(p / 8).copied().unwrap_or(0);
            v = (v << 1) | u64::from((byte >> (7 - p % 8)) & 1);
        }
        v as u32
    }

    // ---- entrada e saída ----------------------------------------------------------------

    /// Entrega palavras do DMA4 ao fluxo.
    pub(crate) fn feed(&mut self, words: &[u32]) {
        // Descarta o que já foi lido, em múltiplos de quadword para manter o BP.
        let drop = (self.pos / 8) & !15;
        if drop >= 1 << 16 {
            self.input.drain(..drop);
            self.pos -= drop * 8;
        }
        for w in words {
            // O fluxo de bits é lido do byte mais baixo para o mais alto de cada palavra.
            self.input.extend_from_slice(&w.to_le_bytes());
        }
    }

    /// Escrita de uma palavra na FIFO de entrada direta; devolve o quadword quando fecha.
    pub(crate) fn write_fifo_word(&mut self, i: u32, v: u32) -> Option<[u32; 4]> {
        self.in_fifo[i as usize] = v;
        (i == 3).then_some(self.in_fifo)
    }

    /// Leitura de uma palavra da FIFO de saída direta (o quadword muda ao ler a palavra 0).
    pub(crate) fn read_fifo_word(&mut self, i: u32) -> u32 {
        if i == 0 {
            let q = self.pop_qword().unwrap_or(0);
            for (w, o) in self.out_fifo.iter_mut().enumerate() {
                *o = (q >> (32 * w)) as u32;
            }
        }
        self.out_fifo[i as usize]
    }

    pub(crate) fn out_qwords(&self) -> usize {
        (self.out.len() - self.out_pos) / 16
    }

    /// Tira um quadword da saída (para o DMA3).
    pub(crate) fn pop_qword(&mut self) -> Option<u128> {
        if self.out_qwords() == 0 {
            return None;
        }
        let mut b = [0u8; 16];
        b.copy_from_slice(&self.out[self.out_pos..self.out_pos + 16]);
        self.out_pos += 16;
        if self.out_pos >= 1 << 16 {
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
        Some(u128::from_le_bytes(b))
    }

    // ---- comandos -----------------------------------------------------------------------

    /// Escrita em `IPU_CMD`. Ignorada se um comando ainda está pendente.
    pub(crate) fn command(&mut self, cmd: u32) {
        if self.pending.is_some() {
            return;
        }
        self.pending = Some(Pending {
            cmd,
            started: false,
            mbs: 0,
        });
        self.stats[0] += 1;
        self.run();
    }

    /// Tenta terminar o comando pendente.
    pub(crate) fn run(&mut self) {
        let Some(mut p) = self.pending else { return };
        if self.exec(&mut p) == Step::Done {
            self.pending = None;
        } else {
            self.pending = Some(p);
        }
    }

    fn fb(cmd: u32) -> usize {
        (cmd & 0x3F) as usize
    }

    fn exec(&mut self, p: &mut Pending) -> Step {
        let cmd = p.cmd;
        match cmd >> 28 {
            0 => {
                // BCLR
                self.input.clear();
                self.pos = (cmd & 0x7F) as usize;
                self.scd = false;
                self.ecd = false;
                Step::Done
            }
            1 => self.idec(p),
            2 => self.bdec(p),
            3 => self.vdec(p),
            4 => {
                // FDEC: pula FB bits e devolve os 32 seguintes
                if !p.started {
                    self.pos += Self::fb(cmd);
                    p.started = true;
                }
                self.scd = false;
                if self.remaining_bits() < 32 {
                    return Step::NeedMore;
                }
                self.cmd_data = self.peek(32);
                Step::Done
            }
            5 => self.setiq(p),
            6 => self.setvq(p),
            7 => self.csc_or_pack(p, false),
            8 => self.csc_or_pack(p, true),
            9 => {
                self.th = (cmd & 0x1FF, (cmd >> 16) & 0x1FF);
                Step::Done
            }
            _ => Step::Done,
        }
    }

    /// Falha de leitura: pouco dado no buffer quer dizer "espere mais"; senão o fluxo é ruim.
    fn fail(&mut self) -> Step {
        if self.remaining_bits() < LOW_WATER_BITS {
            Step::NeedMore
        } else {
            Step::Done
        }
    }

    fn setiq(&mut self, p: &mut Pending) -> Step {
        if !p.started {
            self.pos += Self::fb(p.cmd);
            p.started = true;
        }
        if self.remaining_bits() < 512 {
            return Step::NeedMore;
        }
        let mut m = [[0u8; 8]; 8];
        let scan = inverse_scan_table(false);
        for &(v, u) in scan.iter() {
            m[usize::from(v)][usize::from(u)] = self.peek(8) as u8;
            self.pos += 8;
        }
        if p.cmd & (1 << 27) != 0 {
            self.niq = m;
        } else {
            self.iq = m;
        }
        Step::Done
    }

    fn setvq(&mut self, p: &mut Pending) -> Step {
        if !p.started {
            self.pos += Self::fb(p.cmd);
            p.started = true;
        }
        if self.remaining_bits() < 256 {
            return Step::NeedMore;
        }
        for i in 0..16 {
            let lo = self.peek(8);
            self.pos += 8;
            let hi = self.peek(8);
            self.pos += 8;
            self.vq[i] = (lo | (hi << 8)) as u16;
        }
        Step::Done
    }

    fn csc_or_pack(&mut self, p: &mut Pending, pack: bool) -> Step {
        let cmd = p.cmd;
        if !p.started {
            p.started = true;
            p.mbs = cmd & 0x7FF;
        }
        let rgb16 = cmd & (1 << 27) != 0;
        let need = if pack { 8192 } else { 3072 };
        while p.mbs > 0 {
            if self.remaining_bits() < need {
                return Step::NeedMore;
            }
            let mut bytes = Vec::with_capacity(need / 8);
            for _ in 0..need / 8 {
                bytes.push(self.peek(8) as u8);
                self.pos += 8;
            }
            if pack {
                if rgb16 {
                    for px in bytes.as_chunks::<4>().0 {
                        let (r, g, b) = (u16::from(px[0]), u16::from(px[1]), u16::from(px[2]));
                        let v = (r >> 3) | ((g >> 3) << 5) | ((b >> 3) << 10) | 0x8000;
                        self.out.extend_from_slice(&v.to_le_bytes());
                    }
                } else {
                    // INDX4 (via CLUT) ainda não é feito: devolve índices zero.
                    self.out.extend_from_slice(&[0u8; 128]);
                }
            } else {
                let mut y = [0u8; 256];
                let mut cb = [0u8; 64];
                let mut cr = [0u8; 64];
                y.copy_from_slice(&bytes[..256]);
                cb.copy_from_slice(&bytes[256..320]);
                cr.copy_from_slice(&bytes[320..384]);
                csc(&y, &cb, &cr, rgb16, &mut self.out);
            }
            p.mbs -= 1;
            self.stats[1] += 1;
        }
        Step::Done
    }

    fn vdec(&mut self, p: &mut Pending) -> Step {
        let cmd = p.cmd;
        if !p.started {
            self.pos += Self::fb(cmd);
            p.started = true;
        }
        self.scd = false;
        let base = self.pos / 8;
        let data = self.input.get(base..).unwrap_or(&[]);
        let mut r = BitReader::new(data);
        if r.skip((self.pos % 8) as u32).is_err() {
            return Step::NeedMore;
        }
        let mba_ctx = if self.picture().mp1 {
            MbAddressIncrementContext::mpeg1()
        } else {
            MbAddressIncrementContext::mpeg2()
        };
        let res: MpegResult<u32> = match (cmd >> 26) & 3 {
            0 => MbAddressIncrement::parse(&mut r, mba_ctx).map(|m| u32::from(m.value)),
            1 => MacroblockType::parse(&mut r, self.pct()).map(|t| {
                let mut f = 0;
                if t.macroblock_intra {
                    f |= MB_INTRA;
                }
                if t.macroblock_pattern {
                    f |= MB_PATTERN;
                }
                if t.macroblock_motion_backward {
                    f |= MB_BACKWARD;
                }
                if t.macroblock_motion_forward {
                    f |= MB_FORWARD;
                }
                if t.macroblock_quant {
                    f |= MB_QUANT;
                }
                f
            }),
            2 => self.motion_code(&mut r),
            _ => {
                // dmvector: 0 -> '0', +1 -> '10', -1 -> '11'
                r.read_bit()
                    .and_then(|b| {
                        if b {
                            r.read_bit().map(|n| if n { u32::MAX } else { 1 })
                        } else {
                            Ok(0)
                        }
                    })
                    .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)
            }
        };
        match res {
            Ok(v) => {
                let end = base * 8 + r.bit_position() as usize;
                // Como no hardware: o tamanho do código nos 16 bits de cima e o valor (com
                // sinal, em 16 bits) nos de baixo. Jogos usam o tamanho; com ele zerado o
                // decodificador deles descarta o resto do slice.
                let len = (end - self.pos) as u32;
                self.pos = end;
                self.cmd_data = (v & 0xFFFF) | (len << 16);
                self.ecd = self.cmd_data == 0;
                Step::Done
            }
            Err(_) => self.fail(),
        }
    }

    fn motion_code(&self, r: &mut BitReader<'_>) -> MpegResult<u32> {
        for len in 1..=11u32 {
            let bits = r
                .peek_u32(len)
                .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
            if let Some(&(d, _, _)) = self.motion.iter().find(|&&(_, c, l)| l == len && c == bits) {
                r.skip(len)
                    .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
                return Ok(d as u32);
            }
        }
        Err(oxideav_mpeg12video::Error::InvalidBitstream(
            "motion_code inválido",
        ))
    }

    /// Parâmetros de imagem que `IPU_CTRL` fixa para a decodificação de blocos.
    fn picture(&self) -> Picture {
        Picture {
            mp1: self.ctrl & (1 << 23) != 0,
            ivf: self.ivf(),
            alt: self.alt_scan(),
            idp: self.idp(),
            qst: self.qst(),
        }
    }

    fn bdec(&mut self, p: &mut Pending) -> Step {
        let cmd = p.cmd;
        if !p.started {
            self.pos += Self::fb(cmd);
            p.started = true;
            if cmd & (1 << 26) != 0 {
                self.reset_dc();
            }
        }
        self.scd = false;
        let intra = cmd & (1 << 27) != 0;
        let field = cmd & (1 << 25) != 0;
        let (dc0, dc1_0) = (self.dc, self.dc1);
        let addr = self.mba1;
        let pic = self.picture();
        let base = self.pos / 8;
        let data = self.input.get(base..).unwrap_or(&[]);
        let mut r = BitReader::new(data);
        if r.skip((self.pos % 8) as u32).is_err() {
            return Step::NeedMore;
        }
        let qsc = (cmd >> 16) & 0x1F;
        let res = (|| -> MpegResult<(u32, [[[i16; 8]; 8]; 6])> {
            let cbp = if intra {
                0x3F
            } else {
                u32::from(CodedBlockPattern::parse(&mut r, ChromaFormat::Yuv420)?.cbp)
            };
            let w = if intra { &self.iq } else { &self.niq };
            let dc = DcState {
                m2: &mut self.dc,
                m1: &mut self.dc1,
                addr,
            };
            let blocks = pic.read_blocks(&mut r, qsc, dc, intra, cbp, w)?;
            Ok((cbp, blocks))
        })();
        match res {
            Ok((cbp, blocks)) => {
                self.pos = base * 8 + r.bit_position() as usize;
                self.mba1 += 1;
                self.cbp = cbp;
                let mut mb = Mb::new();
                mb.place(&blocks, field);
                for v in
                    mb.y.iter()
                        .flatten()
                        .chain(mb.cb.iter().flatten())
                        .chain(mb.cr.iter().flatten())
                {
                    let v = if intra { (*v).clamp(0, 255) } else { *v };
                    self.out.extend_from_slice(&v.to_le_bytes());
                }
                self.stats[2] += 1;
                Step::Done
            }
            Err(_) => {
                self.dc = dc0;
                self.dc1 = dc1_0;
                self.fail()
            }
        }
    }

    /// IDEC: decodifica macroblocks intra da fatia até achar um start code.
    fn idec(&mut self, p: &mut Pending) -> Step {
        let cmd = p.cmd;
        if !p.started {
            self.pos += Self::fb(cmd);
            p.started = true;
            self.reset_dc();
            self.scd = false;
            self.ecd = false;
        }
        loop {
            if p.mbs > 0 {
                if self.remaining_bits() < 32 {
                    return Step::NeedMore;
                }
                if self.peek(23) == 0 {
                    self.scd = true;
                    self.ecd = self.peek(32) == 0x0000_01B7;
                    return Step::Done;
                }
            }
            match self.idec_mb(cmd) {
                Ok(()) => {
                    p.mbs += 1;
                    self.stats[1] += 1;
                }
                Err(_) => return self.fail(),
            }
        }
    }

    fn idec_mb(&mut self, cmd: u32) -> MpegResult<()> {
        let dtd = cmd & (1 << 24) != 0;
        let rgb16 = cmd & (1 << 27) != 0;
        let mut qsc = (cmd >> 16) & 0x1F;
        let pic = self.picture();
        let (dc0, dc1_0) = (self.dc, self.dc1);
        let addr = self.mba1;
        let base = self.pos / 8;
        let data = self.input.get(base..).unwrap_or(&[]);
        let mut r = BitReader::new(data);
        r.skip((self.pos % 8) as u32)
            .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
        let res = (|| -> MpegResult<Mb> {
            let ctx = if pic.mp1 {
                MbAddressIncrementContext::mpeg1()
            } else {
                MbAddressIncrementContext::mpeg2()
            };
            MbAddressIncrement::parse(&mut r, ctx)?;
            let t = MacroblockType::parse(&mut r, PictureCodingType::Intra)?;
            let field = dtd
                && r.read_bit()
                    .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
            if t.macroblock_quant {
                qsc = r
                    .read_u32(5)
                    .map_err(|_| oxideav_mpeg12video::Error::ShortHeader)?;
            }
            let dc = DcState {
                m2: &mut self.dc,
                m1: &mut self.dc1,
                addr,
            };
            let blocks = pic.read_blocks(&mut r, qsc, dc, true, 0x3F, &self.iq)?;
            let mut mb = Mb::new();
            mb.place(&blocks, field);
            Ok(mb)
        })();
        match res {
            Ok(mb) => {
                self.pos = base * 8 + r.bit_position() as usize;
                self.mba1 += 1;
                self.cbp = 0x3F;
                let (y, cb, cr) = mb.clamped();
                csc(&y, &cb, &cr, rgb16, &mut self.out);
                Ok(())
            }
            Err(e) => {
                self.dc = dc0;
                self.dc1 = dc1_0;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Junta campos de bits (valor, largura) num fluxo de bytes.
    fn bits(fields: &[(u32, u32)]) -> Vec<u8> {
        let mut bw = BitWriter::new();
        for &(v, n) in fields {
            bw.write_u32(v, n);
        }
        bw.finish()
    }

    fn feed_bytes(ipu: &mut Ipu, bytes: &[u8]) {
        let mut padded = bytes.to_vec();
        while padded.len() % 4 != 0 {
            padded.push(0);
        }
        let words: Vec<u32> = padded
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        ipu.feed(&words);
    }

    /// Macroblock intra de DC zero: tudo cinza 128, vira RGB (130,130,130).
    fn gray_mb() -> Vec<(u32, u32)> {
        let mut f = vec![(1, 1), (1, 1)]; // incremento 1, tipo intra
        for _ in 0..4 {
            f.extend([(0b100, 3), (0b10, 2)]); // DC luma tamanho 0, EOB
        }
        for _ in 0..2 {
            f.extend([(0b00, 2), (0b10, 2)]); // DC croma tamanho 0, EOB
        }
        f
    }

    #[test]
    fn idec_decodes_a_gray_intra_macroblock_to_rgb32() {
        let mut ipu = Ipu::default();
        let mut f = gray_mb();
        f.extend(gray_mb());
        f.push((0, 32)); // start code: 23 zeros terminam a fatia
        f.push((1, 32));
        f.push((0, 32));
        f.push((0, 32));
        feed_bytes(&mut ipu, &bits(&f));
        ipu.command(0x1000_0000 | (1 << 16));
        assert!(!ipu.busy());
        assert!(
            ipu.read_ctrl() & (1 << 15) != 0,
            "SCD deve acusar o fim da fatia"
        );
        assert_eq!(ipu.out_qwords(), 2 * 64);
        let q = ipu.pop_qword().unwrap();
        assert_eq!(q as u32, 0x4082_8282);
    }

    #[test]
    fn bdec_waits_when_a_large_macroblock_may_still_be_arriving() {
        // ~9600 bits que ainda não formam um macrobloco: com quantização fina um macrobloco
        // pode ser maior que isso, então o comando espera em vez de terminar sem saída.
        let mut ipu = Ipu::default();
        feed_bytes(&mut ipu, &[0; 1200]);
        ipu.command(0x2601_0000);
        assert!(ipu.busy());
        assert_eq!(ipu.out_qwords(), 0);
    }

    #[test]
    fn idec_waits_for_more_data_and_resumes() {
        let mut ipu = Ipu::default();
        let bytes = bits(&gray_mb());
        ipu.command(0x1000_0000 | (1 << 16));
        assert!(ipu.busy());
        feed_bytes(&mut ipu, &bytes);
        ipu.run();
        assert!(ipu.busy(), "um macroblock decodificado, a fatia continua");
        assert_eq!(ipu.out_qwords(), 64);
        feed_bytes(&mut ipu, &[0; 4096]);
        ipu.run();
        assert!(!ipu.busy());
    }

    #[test]
    fn fdec_skips_bits_and_returns_the_next_word() {
        let mut ipu = Ipu::default();
        feed_bytes(&mut ipu, &[0xAB, 0xCD, 0xEF, 0x12, 0x34, 0x56]);
        ipu.command(0x4000_0000 | 8);
        assert_eq!(ipu.read_cmd(), 0xCDEF_1234);
        assert_eq!(ipu.top(), 0xCDEF_1234);
    }

    #[test]
    fn vdec_reads_address_increment_and_motion_code() {
        let mut ipu = Ipu::default();
        // incremento 1 ('1'), depois motion_code -1 ('011') e +2 ('0010')
        feed_bytes(&mut ipu, &bits(&[(1, 1), (0b011, 3), (0b0010, 4)]));
        // DATA: tamanho do código em cima, valor de 16 bits com sinal embaixo
        ipu.command(0x3000_0000);
        assert_eq!(ipu.read_cmd(), 1 << 16 | 1);
        ipu.command(0x3000_0000 | (2 << 26));
        assert_eq!(ipu.read_cmd(), 3 << 16 | 0xFFFF);
        ipu.command(0x3000_0000 | (2 << 26));
        assert_eq!(ipu.read_cmd(), 4 << 16 | 2);
    }

    #[test]
    fn csc_converts_planar_yuv_to_rgb32() {
        let mut ipu = Ipu::default();
        let mut mb = vec![16u8; 256]; // Y preto
        mb.extend([128u8; 128]);
        feed_bytes(&mut ipu, &mb);
        ipu.command(0x7000_0000 | 1);
        assert!(!ipu.busy());
        assert_eq!(ipu.pop_qword().unwrap() as u32, 0x4000_0000);
    }

    #[test]
    fn bclr_clears_the_stream_and_sets_the_bit_position() {
        let mut ipu = Ipu::default();
        feed_bytes(&mut ipu, &[0xFF; 32]);
        ipu.command(5);
        assert_eq!(ipu.read_bp() & 0x7F, 5);
        assert_eq!(ipu.out_qwords(), 0);
    }
}

#[cfg(test)]
mod dma_tests {
    use crate::bus::Bus;

    #[test]
    fn csc_pulls_whole_macroblocks_through_dma4_and_out_through_dma3() {
        let mut bus = Bus::new();
        // Dois macroblocos 4:2:0 crus (384 bytes cada): Y=128, Cb=Cr=128 (cinza).
        for i in 0..(2 * 384 / 16) {
            bus.write128(0x10_0000 + 16 * i, u128::from_le_bytes([128; 16]));
        }
        bus.write32(0x1000_E000, 1);
        bus.write32(0x1000_B010, 0x20_0000);
        bus.write32(0x1000_B020, 128);
        bus.write32(0x1000_B000, 0x100);
        bus.write32(0x1000_B410, 0x10_0000);
        bus.write32(0x1000_B420, 48);
        bus.write32(0x1000_B400, 0x101);
        bus.write32(0x1000_2000, 0x7000_0002);
        assert_eq!(bus.read32(0x1000_B420), 0, "DMA4 entregou tudo");
        assert_eq!(bus.read32(0x1000_B020), 0, "DMA3 recebeu 2 x 64 qwords");
        assert_eq!(bus.read32(0x20_0000) & 0x00FF_FFFF, 0x0082_8282);
        assert_eq!(bus.read32(0x20_0000 + 2 * 1024 - 4) & 0x00FF_FFFF, 0x0082_8282);
    }
}
