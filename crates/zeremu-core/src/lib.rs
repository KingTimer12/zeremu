//! Núcleo do zeremu.
//!
//! Estado atual (experimental): lê imagens ISO de PS2 (ISO 9660), identifica o jogo pelo
//! `SYSTEM.CNF`, valida dumps de BIOS, carrega o ELF de boot na RAM do EE e executa um
//! interpretador parcial do R5900. Também liga o console pela BIOS real, com o IOP (R3000A),
//! a SIF, DMA, temporizadores, INTC e o CDVD. O GS desenha em software; o VU1 roda microprogramas; o SPU2 toca vozes ADPCM e o PCM por ADMA (sem reverb); o VU0 ainda não existe.

pub mod bios;
pub mod bus;
pub mod disc;
pub mod ee;
pub mod elf;
pub mod error;
pub mod gs;
pub mod hw;
pub mod iop;
pub mod iso;
pub mod machine;
pub mod tlb;
pub mod vu;

pub use bios::BiosInfo;
pub use disc::{GameInfo, Region};
pub use error::{Error, Result};
pub use gs::Frame;
pub use hw::cdvd::{DiscImage, IsoFile};
pub use hw::memcard::{MEMCARD_SIZE, Memcard};
pub use hw::pad::PadInput;
pub use machine::{BootMode, Machine, RunReport, StopReason};
